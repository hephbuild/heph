#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! End-to-end coverage for credentials as targets.
//!
//! These tests go through the real `Engine` (provider, BUILD-file evaluation,
//! driver registry, `get_def`, `execute`) and do not call the driver directly,
//! because they test how the parts work together:
//!
//! - a declaration resolves;
//! - a reference is an edge that the cache key does not hold;
//! - the material of the chosen source reaches the target's environment;
//! - a mistake fails where the author of the BUILD file sees it.
//!
//! Most tests of the chain use the `env` and `file` source kinds, which need no
//! network and no vendor CLI. A test that needs an endpoint or a command
//! supplies its own.

mod common;

use anyhow::Context as _;
use common::Workspace;
use heph::engine::credential::StoreLookup;
use std::sync::Arc;

/// `EResult` has no `Debug`, so `expect_err` will not compile. Unwrap the error
/// side explicitly instead.
fn expect_err<T>(r: anyhow::Result<T>, what: &str) -> anyhow::Error {
    match r {
        Ok(_) => panic!("{what}"),
        Err(e) => e,
    }
}

/// Set a host variable for the duration of one test.
///
/// An `env` source reads the environment of the process, so a test of one has to
/// change it. The drop restores the previous value. A failure then does not leak
/// into another test, and a variable that the runner itself sets (`CI`,
/// `GITHUB_ACTIONS` on GitHub) is put back.
struct EnvVar(&'static str, Option<std::ffi::OsString>);

impl EnvVar {
    fn set(name: &'static str, value: &str) -> Self {
        let was = std::env::var_os(name);
        // SAFETY: these tests run on their own variables, or hold the lock that
        // serialises a shared one, and each guard restores its own on drop.
        unsafe { std::env::set_var(name, value) };
        Self(name, was)
    }

    fn unset(name: &'static str) -> Self {
        let was = std::env::var_os(name);
        // SAFETY: see `set`.
        unsafe { std::env::remove_var(name) };
        Self(name, was)
    }
}

impl Drop for EnvVar {
    fn drop(&mut self) {
        match &self.1 {
            // SAFETY: see `set`.
            Some(v) => unsafe { std::env::set_var(self.0, v) },
            // SAFETY: see `set`.
            None => unsafe { std::env::remove_var(self.0) },
        }
    }
}

/// Held by every test that sets or reads `CI` or `GITHUB_ACTIONS`, which
/// GitHub sets on its runners: on threads of one process, one test's value
/// would be another's.
static CI_JOB: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Held by every test that sets the `generic` OIDC provider's variables. The
/// provider reads `HEPH_OIDC_TOKEN` before `HEPH_OIDC_TOKEN_FILE`, so two such
/// tests on threads of one process would read each other's token.
static GENERIC_OIDC: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn def_hash(engine: &Arc<heph::engine::Engine>, addr: &str) -> anyhow::Result<Vec<u8>> {
    let addr = heph::htaddr::parse_addr(addr)?;
    let def = Arc::clone(engine)
        .get_def(engine.new_state(), &addr)
        .await?;
    Ok(def.target_def.hash.clone())
}

async fn hashin(engine: &Arc<heph::engine::Engine>, addr: &str) -> anyhow::Result<String> {
    let addr = heph::htaddr::parse_addr(addr)?;
    Ok(Arc::clone(engine)
        .meta(engine.new_state(), &addr)
        .await?
        .hashin)
}

// ---------------------------------------------------------------------------
// The declaration
// ---------------------------------------------------------------------------

/// The driver is registered and a declaration resolves. Without this, every
/// other test fails with "driver not found" and none says why.
#[tokio::test]
async fn a_credential_declaration_resolves_through_the_engine() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(
    name    = "token",
    driver  = "auth.credential",
    sources = [heph.auth.env(["MY_TOKEN"])],
    present = {"env": {"MY_TOKEN": "${my_token}"}},
)
"#,
    );
    let spec = ws.get_spec("//auth:token").await?;
    assert_eq!(spec.driver, "auth.credential");
    heph::plugincredential::parse_declaration(&spec)?;
    Ok(())
}

/// The `auth` plugin has a driver and functions, and no provider: `heph.auth.*`
/// resolves from the plugin's functions, and `auth.credential` runs the
/// declaration.
#[tokio::test]
async fn credential_driver_and_auth_functions_come_from_the_auth_bundle() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.oidc("auth.generic")],
       present = {"env": {"TOK": "${id_token}"}})"#,
    );
    let spec = ws.get_spec("//auth:t").await?;
    assert_eq!(spec.driver, "auth.credential");
    heph::plugincredential::parse_declaration(&spec)?;

    let mut providers: Vec<&str> = ws
        .engine
        .providers_by_name
        .keys()
        .map(String::as_str)
        .collect();
    providers.sort_unstable();
    // `plugin` is the engine's own provider of plugin files, registered in
    // every engine. The point is that no `auth` provider is listed.
    assert_eq!(providers, ["buildfile", "fs", "plugin", "query"]);
    assert!(ws.engine.function_registry().get("auth", "oidc").is_some());
    Ok(())
}

/// A declaration produces no artifacts, so resolving one directly gives an empty
/// result, not an error. It also acquires nothing: `heph run //auth:aws` must not
/// sign anyone in.
#[tokio::test]
async fn resolving_a_declaration_directly_acquires_nothing() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["ABSENT_EVERYWHERE"])],
       present = {"env": {"T": "${absent_everywhere}"}})"#,
    );
    // No source of this chain applies here. The run still succeeds, because it
    // does not walk the chain.
    let result = ws.run("//auth:t").await?;
    assert!(result.artifacts.is_empty());
    Ok(())
}

/// An empty chain can never give a credential, so it fails at the declaration
/// and not at the first consumer.
#[tokio::test]
async fn an_empty_chain_fails_at_the_declaration() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential", sources = [])"#,
    );
    let err = expect_err(ws.run("//auth:t").await, "an empty chain must not resolve");
    assert!(format!("{err:#}").contains("at least one"), "{err:#}");
    Ok(())
}

/// A presentation carries only material and handles. A region selects content, so
/// a presentation has no key for one and refuses it as an unknown key.
#[tokio::test]
async fn configuration_has_nowhere_to_hide_in_a_presentation() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["T"])],
       present = {"env": {"T": "${t}"}, "region": "eu-west-1"})"#,
    );
    let err = expect_err(
        ws.run("//auth:t").await,
        "a region must not be a presentation",
    );
    let msg = format!("{err:#}");
    // The `SpecStruct` derive names the unknown key. The driver's context, kept
    // as a hint beside the suggestions, says where configuration belongs.
    assert!(msg.contains("region"), "{msg}");
    // The recorded failure, as a renderer reads it: `run` flattens it to its
    // message.
    let rs = ws.engine.new_state();
    let addr = heph::htaddr::parse_addr("//auth:t")?;
    let run = ws
        .engine
        .clone()
        .result_addr(
            rs.clone(),
            &addr,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await;
    assert!(run.is_err(), "a region must not be a presentation");
    let failures = rs.take_failures();
    let failure = failures.first().context("a recorded failure")?;
    let hints: Vec<&str> = failure
        .record
        .diagnostic
        .hints
        .iter()
        .filter(|h| h.kind == hcore::diagnostic::HintKind::Other)
        .map(|h| h.text.as_str())
        .collect();
    assert!(
        hints
            .iter()
            .any(|h| h.contains("hashed input on the consumer")),
        "the failure must say where it does belong: {msg}; hints {hints:?}"
    );
    Ok(())
}

/// The parser refuses a key like `region` (the test above), but it does not refuse
/// a value that selects content: `present = {"env": {"AWS_REGION": "eu-west-1"}}`
/// is accepted. `heph.aws.web_identity` carries a role ARN in the same shape. An
/// ARN is a handle and not a selector, and heph cannot tell the two apart.
///
/// So this part of the rule is a convention: a target whose output depends on
/// which identity ran it is not cacheable, and says so with `cache = False`.
#[tokio::test]
async fn a_literal_value_in_a_presentation_is_accepted_and_is_a_convention_not_a_check()
-> anyhow::Result<()> {
    let _guard = EnvVar::set("HEPH_E2E_CONV_TOKEN", "v");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_CONV_TOKEN"])],
       present = {"env": {"TOKEN": "${heph_e2e_conv_token}",
                          "AWS_ROLE_ARN": "arn:aws:iam::123456789012:role/deployer"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$AWS_ROLE_ARN\" > o.txt"])"#,
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:a").await?),
        "arn:aws:iam::123456789012:role/deployer"
    );
    Ok(())
}

/// Held by every test of the CAs of the machine, because they read or set
/// `SSL_CERT_FILE`.
static CA_ENV: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A machine whose admin added the CA of `added`, and that trusts the CA of `public`
/// as a public one. heph has the environment of this process.
fn machine_of(
    added: &tls_testkit::Interceptor,
    public: &tls_testkit::Interceptor,
) -> anyhow::Result<hexecrunner::machine::settings::MachineConfig> {
    use hexecrunner::machine::certs::parse;
    use hexecrunner::machine::settings::{MachineConfig, Mode};
    use hexecrunner::machine::store::{OsCas, OsStore};

    struct Admin(OsCas);
    impl OsStore for Admin {
        fn read(&self) -> anyhow::Result<OsCas> {
            Ok(self.0.clone())
        }
    }
    let certs = |of: &tls_testkit::Interceptor| parse(of.ca_pem().as_bytes());
    Ok(MachineConfig {
        mode: Mode::Auto,
        store: Arc::new(Admin(OsCas {
            added: certs(added)?.into_iter().collect(),
            public: certs(public)?.into_iter().collect(),
            ..OsCas::default()
        })),
        env: std::env::vars_os().collect(),
        ..MachineConfig::default()
    })
}

/// A credential that passes `SSL_CERT_FILE` has chosen its CAs, so heph sets no CA
/// variable. Any other CA variable that it passes keeps the value of the host. The
/// login of an `exec` source has the user's whole environment: there `SSL_CERT_FILE`
/// gets the bundle unless the credential passes it, and other variables stay.
#[tokio::test]
async fn a_ca_file_that_a_credential_passes_from_the_host_stays() -> anyhow::Result<()> {
    use heph::engine::credential::{Chain, parse_for_fetch, source_login};
    use heph::engine::sign_in_fixture::{Control, ScriptedTerminal, plugin};
    use heph::htaddr::parse_addr;
    use hexecrunner::machine::variables::CaVars;
    use hplugin::credential::source::LoginRequest;
    use std::os::unix::fs::PermissionsExt as _;

    const MAIN: &str = "SSL_CERT_FILE";
    const TOOL: &str = "HEPH_E2E_LOGIN_CERT_FILE";
    let _lock = CA_ENV.lock().await;
    let (added, public) = (
        tls_testkit::Interceptor::start()?,
        tls_testkit::Interceptor::start()?,
    );
    let dir = tempfile::tempdir()?;
    let host = dir.path().join("host.pem");
    std::fs::write(&host, public.ca_pem())?;
    let host = host.display().to_string();
    // `see <name>` writes to `<name>` what it got.
    let see = dir.path().join("see");
    let script = r#"#!/bin/sh
echo "${SSL_CERT_FILE:-none}|${HEPH_E2E_LOGIN_CERT_FILE:-none}" > "${0%/*}/$1"
printf '{"token":"secret"}'
"#;
    std::fs::write(&see, script)?;
    std::fs::set_permissions(&see, std::fs::Permissions::from_mode(0o755))?;
    let see = see.display();

    // The value of `SSL_CERT_FILE` on the host, what the credential passes, and what
    // the commands `acquire` and `login` of both kinds of source get.
    let (bundle, none) = ("bundle", "none");
    let host = host.as_str();
    for (main, passed, acquire, exec_login, account_login) in [
        (host, "", [bundle; 2], [bundle, host], [bundle; 2]),
        (host, TOOL, [bundle, host], [bundle, host], [bundle, host]),
        (host, MAIN, [host, none], [host, host], [host, none]),
        // An `exec` source does not pass an empty variable. A sign-in does.
        ("", MAIN, [bundle; 2], [bundle, host], [none; 2]),
    ] {
        let _guards = [EnvVar::set(MAIN, main), EnvVar::set(TOOL, host)];
        let control = Arc::new(Control::default());
        let ws = htestkit::WorkspaceBuilder::new()?
            .with_machine(machine_of(&added, &public)?)
            .with_ca_vars(CaVars::new([TOOL.to_string()]))
            .with_provider(|init| {
                Box::new(heph::pluginbuildfile::Provider::new(
                    init.root.to_path_buf(),
                    init.runtime.clone(),
                    Arc::clone(&init.functions),
                ))
            })
            .with_plugin("fake", |_| Ok(plugin(control)))
            .build()?;
        let names = match passed {
            "" => "[]".to_string(),
            name => format!(r#"["{name}"]"#),
        };
        ws.write_build_file(
            "p",
            &format!(
                r#"target(name = "exec", driver = "auth.credential", ttl = "10m",
       sources = [heph.auth.exec(["{see}", "exec-acquire"], login = [["{see}", "exec-login"]],
                                 fields = {{"token": "token"}}, pass_env = {names})],
       present = {{"env": {{"TOKEN": "${{token}}"}}}})
target(name = "account", driver = "auth.credential",
       sources = [{{"kind": "fake.account", "config": {{
           "session": "s1", "account": "111", "roles": ["dev"], "cli": "{see}",
           "pass_env": {names}}}}}],
       present = {{"env": {{"TOKEN": "${{token}}"}}}})
"#
            ),
        );

        let engine = &ws.engine;
        for name in ["exec", "account"] {
            let (rs, addr) = (engine.new_state(), parse_addr(&format!("//p:{name}"))?);
            let spec = Arc::clone(engine).get_spec(Arc::clone(&rs), &addr).await?;
            let def = parse_for_fetch(&spec)?;
            if name == "account" {
                let request = LoginRequest {
                    reauth: false,
                    rechoose: false,
                };
                let terminal = ScriptedTerminal::none();
                let login = engine.run_source_login(&rs, &addr, &def, 0, request, &terminal);
                login.await?;
            } else {
                let source = def.sources.first().context("a source")?;
                let argv = source_login(source).first().context("a login")?;
                let status = engine.run_login(&rs, &addr, source, argv).await?;
                anyhow::ensure!(status.success(), "{status}");
            }
            let (rs, chain) = (engine.new_state(), Chain::root());
            engine.acquire_credential(&rs, &addr, &chain).await?;
        }

        for (command, want) in [
            ("exec-acquire", acquire),
            ("exec-login", exec_login),
            ("login", account_login),
        ] {
            let got = std::fs::read_to_string(dir.path().join(command))?;
            let got = got.trim_end().split('|').map(|value| {
                let is_bundle = value.contains("/machine/") && value.ends_with(".pem");
                if is_bundle { bundle } else { value }
            });
            assert_eq!(
                got.collect::<Vec<_>>(),
                want,
                "{command}, which passes {names}, with {MAIN}={main}"
            );
        }
    }
    Ok(())
}

/// heph points a CA variable at this machine's bundle only if no credential or
/// target sets it. A variable from the config also keeps a value of the host that the
/// target passes. The test is in this
/// binary because `pass_env` reads the environment of the process. The other tests
/// are in `e2e/added_cas*.rs`.
#[tokio::test]
async fn a_credential_and_a_declared_value_come_before_the_machines_cas() -> anyhow::Result<()> {
    use heph::{pluginbuildfile, pluginexec};
    use hexecrunner::machine::variables::CaVars;

    let _lock = CA_ENV.lock().await;
    let interceptor = tls_testkit::Interceptor::start()?;
    let dir = tempfile::tempdir()?;
    let file = |name: &str, text: &str| -> anyhow::Result<String> {
        let path = dir.path().join(name);
        std::fs::write(&path, text)?;
        Ok(path.display().to_string())
    };
    let public_ca = tls_testkit::Interceptor::start()?;
    let host = file("host.pem", public_ca.ca_pem())?;
    let notes = file("notes", "no certificate")?;
    let token = file("token.json", r#"{"t": "t"}"#)?;
    let _guards = [
        EnvVar::set("AWS_CA_BUNDLE", &host),
        EnvVar::set("HEPH_E2E_TOOL_CERT_FILE", &host),
        EnvVar::set("HEPH_E2E_NOTES", &notes),
    ];
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_machine(machine_of(&interceptor, &public_ca)?)
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(
            pluginexec::Driver::new_bash()
                .with_host_path()
                .with_ca_variables(CaVars::new(["HEPH_E2E_TOOL_CERT_FILE".to_string()])),
        ))
        .build()?;
    let credential = |name: &str, variable: &str| {
        format!(
            r#"target(name = "{name}", driver = "auth.credential",
       sources = [heph.auth.file("{token}", fields = {{"t": "t"}})],
       present = {{"env": {{"{variable}": "{host}", "TOKEN": "${{t}}"}}}})
"#
        )
    };
    let credentials = credential("tool", "HEPH_E2E_TOOL_CERT_FILE");
    ws.write_build_file(
        "auth",
        &(credentials + &credential("main", "SSL_CERT_FILE")),
    );
    let show = |name: &str, extra: &str| {
        let line = "${SSL_CERT_FILE:-}|${AWS_CA_BUNDLE:-}|${HEPH_E2E_TOOL_CERT_FILE:-}|${HEPH_E2E_NOTES:-}";
        format!(
            "target(name = \"{name}\", driver = \"bash\", out = \"{name}.txt\", cache = False, run = '''echo \"{line}\" > $OUT''', {extra})\n"
        )
    };
    let client = env!("CARGO_BIN_EXE_tls-client");
    let addr = interceptor.addr();
    ws.write_build_file(
        "p",
        &[
            show("all", r#"runtime_pass_env = ["*"]"#),
            show("plain", ""),
            show("cred_tool", r#"credentials = ["//auth:tool"]"#),
            show("cred_main", r#"credentials = ["//auth:main"]"#),
            show("declared", r#"env = {"HEPH_E2E_TOOL_CERT_FILE": "/mine.pem"}"#),
            show("chosen", r#"runtime_env = {"SSL_CERT_FILE": "/mine.pem"}"#),
            format!(
                "target(name = \"client\", driver = \"bash\", out = \"client.txt\", cache = False, run = '''SSL_CERT_FILE=\"$HEPH_E2E_TOOL_CERT_FILE\" '{client}' {addr} example.com > $OUT''')\n"
            ),
        ]
        .concat(),
    );
    let mut got = std::collections::BTreeMap::new();
    for name in [
        "all",
        "plain",
        "cred_tool",
        "cred_main",
        "declared",
        "chosen",
    ] {
        let line = common::artifact_string(&*ws.run(&format!("//p:{name}")).await?);
        let values = line.trim_end().split('|').map(|v| {
            let is_bundle = v.contains("/machine/") && v.ends_with(".pem");
            if is_bundle { "bundle" } else { v }.to_string()
        });
        got.insert(name, values.collect::<Vec<_>>());
    }
    let bundle = "bundle";
    // The bundle can lack the CAs in a file that another variable of the host names.
    assert_eq!(got["all"], [bundle, &host, &host, &notes]);
    assert_eq!(got["plain"], [bundle, "", bundle, ""]);
    assert_eq!(got["cred_tool"], [bundle, "", &host, ""]);
    assert_eq!(got["declared"], [bundle, "", "/mine.pem", ""]);
    // With its own `SSL_CERT_FILE`, the target has chosen its CAs.
    assert_eq!(got["cred_main"], [&host, "", "", ""]);
    assert_eq!(got["chosen"], ["/mine.pem", "", "", ""]);
    assert_eq!(
        common::artifact_string(&*ws.run("//p:client").await?),
        "trusted: intercepted\n"
    );
    Ok(())
}

/// A reference to a target that is not a credential is a mistake in the BUILD
/// file. Without this check it shows only later, as a target with no identity.
/// The error names both targets.
#[tokio::test]
async fn referencing_a_non_credential_target_names_both_ends() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "app",
        r#"
target(name = "notacred", driver = "bash", run = "true", out = [])
target(name = "a", driver = "bash", run = "true", credentials = ["//app:notacred"], out = [])
"#,
    );
    let err = expect_err(
        ws.run("//app:a").await,
        "referencing a bash target as a credential must fail",
    );
    let msg = format!("{err:#}");
    assert!(msg.contains("//app:notacred"), "{msg}");
    assert!(msg.contains("`deps`"), "must suggest the fix: {msg}");
    Ok(())
}

/// `get_def` fails on a mistake in the BUILD file, so `heph query` and
/// `heph inspect def` report it before anything executes.
#[tokio::test]
async fn a_bad_reference_is_caught_without_executing_anything() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "app",
        r#"
target(name = "notacred", driver = "bash", run = "true", out = [])
target(name = "a", driver = "bash", run = "true", credentials = ["//app:notacred"], out = [])
"#,
    );
    let addr = heph::htaddr::parse_addr("//app:a")?;
    let err = expect_err(
        Arc::clone(&ws.engine)
            .get_def(ws.engine.new_state(), &addr)
            .await,
        "resolution must fail at get_def",
    );
    assert!(format!("{err:#}").contains("//app:notacred"), "{err:#}");
    Ok(())
}

// ---------------------------------------------------------------------------
// A credential and the cache key
// ---------------------------------------------------------------------------

/// **Nothing about a credential enters the consumer's key**: not the reference,
/// not the declaration, not the names of the variables it presents.
///
/// `hashin` covers only the inputs with `hashed: true`, and a credential
/// reference sets both `hashed` and `runtime` to false.
#[tokio::test]
async fn referencing_a_credential_does_not_change_the_consumer_hash() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["MY_TOKEN"])],
       present = {"env": {"MY_TOKEN": "${my_token}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", run = "true", out = [])"#,
    );
    let before_def = def_hash(&ws.engine, "//app:a").await?;
    let before_hashin = hashin(&ws.engine, "//app:a").await?;

    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", run = "true", out = [],
       credentials = ["//auth:t"])"#,
    );
    let engine = ws.reopen()?;
    let after_def = def_hash(&engine, "//app:a").await?;
    let after_hashin = hashin(&engine, "//app:a").await?;

    assert_eq!(
        before_def, after_def,
        "a credential reference must not move the def hash"
    );
    assert_eq!(
        before_hashin, after_hashin,
        "a credential reference must not move the input hash — this is the whole contract"
    );
    Ok(())
}

/// The contents of the declaration are not in the key either. A change to the
/// variable a credential presents, or to its sources, must not rebuild its
/// consumers: the outputs of a target must be the same whichever identity it got.
#[tokio::test]
async fn changing_the_declaration_does_not_rebuild_consumers() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["A"])],
       present = {"env": {"A": "${a}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", run = "true", out = [],
       credentials = ["//auth:t"])"#,
    );
    let before = hashin(&ws.engine, "//app:a").await?;

    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["B"]), heph.auth.env(["B", "C"])],
       ttl     = "10m",
       present = {"env": {"TOTALLY_DIFFERENT": "${b}"}})"#,
    );
    let engine = ws.reopen()?;
    let after = hashin(&engine, "//app:a").await?;
    assert_eq!(
        before, after,
        "a declaration change must not reach a consumer"
    );
    Ok(())
}

/// The edge is in the graph although it is not in the key. So `heph query revdeps`
/// can say who needs an identity, and a wrong address is an ordinary resolution
/// failure, not a 403 much later.
#[tokio::test]
async fn a_credential_reference_is_an_edge_the_graph_can_see() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["A"])], present = {"env": {"A": "${a}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", run = "true", out = [],
       credentials = ["//auth:t"])"#,
    );
    let addr = heph::htaddr::parse_addr("//app:a")?;
    let def = Arc::clone(&ws.engine)
        .get_def(ws.engine.new_state(), &addr)
        .await?;
    let input = def
        .target_def
        .inputs
        .iter()
        .find(|i| i.origin_id.starts_with("credential|"))
        .expect("the reference is an input");
    assert!(
        !input.hashed,
        "a credential must not feed the consumer's key"
    );
    assert!(
        !input.runtime,
        "a credential materializes nothing through the input path"
    );
    assert_eq!(input.r#ref.r#ref.format(), "//auth:t");
    Ok(())
}

/// A duplicate reference presents one set of variables twice, which does nothing.
/// The error names it, so that the author can remove it.
#[tokio::test]
async fn a_duplicate_reference_is_rejected() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["A"])], present = {"env": {"A": "${a}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", run = "true", out = [],
       credentials = ["//auth:t", "//auth:t"])"#,
    );
    let err = expect_err(ws.run("//app:a").await, "a duplicate must not resolve");
    assert!(format!("{err:#}").contains("twice"), "{err:#}");
    Ok(())
}

/// If two credentials of one target present the same variable, one of them has no
/// effect and nothing shows it. So heph refuses the target.
#[tokio::test]
async fn two_credentials_claiming_one_variable_are_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "a", driver = "auth.credential",
       sources = [heph.auth.env(["A"])], present = {"env": {"TOKEN": "${a}"}})
target(name = "b", driver = "auth.credential",
       sources = [heph.auth.env(["B"])], present = {"env": {"TOKEN": "${b}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "x", driver = "bash", run = "true", out = [],
       credentials = ["//auth:a", "//auth:b"])"#,
    );
    let err = expect_err(ws.run("//app:x").await, "a collision must not resolve");
    let msg = format!("{err:#}");
    assert!(msg.contains("TOKEN"), "{msg}");
    assert!(msg.contains("shadow"), "{msg}");
    Ok(())
}

// ---------------------------------------------------------------------------
// The chain, and what reaches the target
// ---------------------------------------------------------------------------

/// The first source of the chain does not apply here and the second does. The
/// target can read the material of the second.
#[tokio::test]
async fn the_first_applicable_source_wins_and_its_material_reaches_the_target() -> anyhow::Result<()>
{
    // The oidc source applies wherever `GITHUB_ACTIONS` is true and another
    // test has pointed the job's token endpoint at its own server.
    let _ci = CI_JOB.lock().await;
    let _gha = EnvVar::unset("GITHUB_ACTIONS");
    let _guard = EnvVar::set("HEPH_E2E_CRED_TOKEN", "sekrit-token-value");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(
    name    = "t",
    driver  = "auth.credential",
    sources = [
        # Not here: there is no OIDC endpoint in a test process.
        heph.auth.oidc("gh.actions", audience = "x",
                       present = {"env": {"TOKEN": "${id_token}"}}),
        # Here.
        heph.auth.env(["HEPH_E2E_CRED_TOKEN"]),
    ],
    present = {"env": {"TOKEN": "${heph_e2e_cred_token}"}},
)
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$TOKEN\" > o.txt"])"#,
    );
    let out = common::artifact_string(&*ws.run("//app:a").await?);
    assert_eq!(out, "sekrit-token-value");
    Ok(())
}

/// When no source applies, which is a common failure in CI, the failure says why
/// each source was skipped and how to fix it.
#[tokio::test]
async fn a_chain_that_applies_nowhere_prints_the_walk_and_the_fix() -> anyhow::Result<()> {
    // Its oidc source's `when` reads `GITHUB_ACTIONS`, which another test
    // sets.
    let _ci = CI_JOB.lock().await;
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(
    name    = "t",
    driver  = "auth.credential",
    sources = [
        heph.auth.oidc("gh.actions", audience = "sts.amazonaws.com",
                       present = {"env": {"T": "${id_token}"}}),
        heph.auth.env(["HEPH_E2E_SURELY_UNSET"]),
    ],
    present = {"env": {"T": "${heph_e2e_surely_unset}"}},
)
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", run = "true", out = [], cache = False,
       credentials = ["//auth:t"])"#,
    );
    let err = expect_err(ws.run("//app:a").await, "no source applies");
    let msg = format!("{err:#}");
    assert!(msg.contains("no source applies here"), "{msg}");
    // The walk is a typed field of the failure's record, which every renderer
    // draws from. It is not in the error's text: `run` flattens a failure to
    // its message, so read the recorded failure itself.
    let rs = ws.engine.new_state();
    let addr = heph::htaddr::parse_addr("//app:a")?;
    let run = ws
        .engine
        .clone()
        .result_addr(
            rs.clone(),
            &addr,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await;
    assert!(run.is_err(), "no source applies: {msg}");
    let failures = rs.take_failures();
    let failure = failures.first().context("a recorded failure")?;
    let walk = failure
        .record
        .credential_walk
        .as_ref()
        .with_context(|| format!("a typed walk: {:?}", failure.record))?;
    assert_eq!(walk.addr, "//auth:t");
    // Every source, in order, with why it was skipped.
    let sources: Vec<_> = walk.sources.iter().map(|s| s.source.as_str()).collect();
    // `oidc("gh.actions")` is the http source of `heph.gh.actions_id_token`.
    assert_eq!(
        sources,
        [
            "http($ACTIONS_ID_TOKEN_REQUEST_URL&audience=sts.amazonaws.com)",
            "env(HEPH_E2E_SURELY_UNSET)"
        ],
        "{walk:?}"
    );
    assert!(walk.sources.iter().all(|s| !s.chosen), "{walk:?}");
    let oidc = &walk.sources[0];
    // Outside GitHub Actions its `when` fails. Inside, the job's token endpoint
    // is unset.
    assert!(
        oidc.skipped.as_deref().is_some_and(
            |s| s.contains("GITHUB_ACTIONS") || s.contains("ACTIONS_ID_TOKEN_REQUEST_URL")
        ),
        "{oidc:?}"
    );
    // The fix, on the source that it is for.
    assert!(oidc.hint.contains("id-token: write"), "{oidc:?}");
    Ok(())
}

/// When a source applies but fails to acquire, the chain stops. If it went on to
/// the next source, a wrong role in CI would silently give the target whatever
/// ambient identity the runner has.
#[tokio::test]
async fn an_acquire_failure_does_not_fall_through_to_the_next_source() -> anyhow::Result<()> {
    let ws = Workspace::new();
    // The path of the `file` source exists, so the source applies, but the file
    // is not the JSON that its `fields` map needs. The probe passes, the acquire
    // fails, and the chain must stop. The fallback yields `token` too, because a
    // source whose fields never meet the presentation is refused at parse.
    ws.write_file("secrets/creds.json", "this is not json");
    let root = ws.dir.path().display().to_string();
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(
    name    = "t",
    driver  = "auth.credential",
    sources = [
        heph.auth.file("{root}/secrets/creds.json", fields = {{"token": "access_token"}}),
        heph.auth.exec(["sh", "-c", "printf '{{\"t\":\"the-wrong-identity\"}}'"],
            fields = {{"token": "t"}}),
    ],
    present = {{"env": {{"T": "${{token}}"}}}},
)
"#
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
    let err = expect_err(ws.run("//app:a").await, "an acquire failure is terminal");
    let msg = format!("{err:#}");
    assert!(msg.contains("not JSON"), "{msg}");
    assert!(
        !msg.contains("the-wrong-identity"),
        "the chain must not have reached the next source"
    );
    Ok(())
}

/// `when` is a fixed set of conditions that heph evaluates. A source whose `when`
/// does not hold here is skipped before its probe runs.
#[tokio::test]
async fn when_selects_a_source_before_any_probe() -> anyhow::Result<()> {
    let _guard = EnvVar::set("HEPH_E2E_LAPTOP_TOKEN", "laptop");
    let other_os = if cfg!(target_os = "macos") {
        "linux"
    } else {
        "darwin"
    };
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(
    name    = "t",
    driver  = "auth.credential",
    sources = [
        heph.auth.env(["HEPH_E2E_LAPTOP_TOKEN"], when = "os:{other_os}",
                      present = {{"env": {{"T": "never"}}}}),
        heph.auth.env(["HEPH_E2E_LAPTOP_TOKEN"]),
    ],
    present = {{"env": {{"T": "${{heph_e2e_laptop_token}}"}}}},
)
"#
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:a").await?),
        "laptop"
    );
    Ok(())
}

/// heph writes a presented file **beside** the workspace directory, never inside
/// it. The collection of outputs walks the workspace directory and packs every
/// regular file that matches. A token file inside it would go into the local
/// cache, and from there to the shared remote cache.
#[tokio::test]
async fn a_presented_file_is_never_collected_as_an_output() -> anyhow::Result<()> {
    let _guard = EnvVar::set("HEPH_E2E_FILE_TOKEN", "file-material");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_FILE_TOKEN"])],
       present = {"files": {"tok": "${heph_e2e_file_token}"},
                  "env":   {"TOKFILE": "${file:tok}"}})"#,
    );
    // The output glob `**/*` collects everything, so it would pack a presented
    // file that was inside the workspace directory.
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "**/*", cache = False,
       credentials = ["//auth:t"],
       run = ["cat \"$TOKFILE\" > seen.txt"])"#,
    );
    let result = ws.run("//app:a").await?;
    let paths = common::artifact_paths(&result);
    // The target read the file.
    let seen = paths
        .iter()
        .any(|p| p.to_string_lossy().ends_with("seen.txt"));
    assert!(
        seen,
        "the target must have read the presented file: {paths:?}"
    );
    // No artifact is the token file itself.
    for p in &paths {
        let s = p.to_string_lossy();
        assert!(
            !s.contains(".heph/auth"),
            "a presented credential file must never be collected: {s}"
        );
        assert!(!s.ends_with("/tok"), "{s}");
    }
    Ok(())
}

/// Material never reaches `log.txt`, the TUI, the failure event or the cache,
/// because heph scrubs a target's output before it goes to any of them.
///
/// The target of this test fails on purpose. The log of a failed run is copied
/// into the failure event, the JSON output and the CI report. The sandbox of a
/// failed run can also survive (`--keep-failed-sandboxes`), so the test can read
/// `log.txt` back.
#[tokio::test]
async fn credential_material_is_scrubbed_from_a_targets_output() -> anyhow::Result<()> {
    let _guard = EnvVar::set("HEPH_E2E_LOUD_TOKEN", "extremely-secret-value");
    let ws = Workspace::keeping_failed_sandboxes();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_LOUD_TOKEN"])],
       present = {"env": {"TOKEN": "${heph_e2e_loud_token}"}})"#,
    );
    // A build step that prints its own credential and then fails, which is when
    // the log is copied into an event.
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = [], cache = False,
       credentials = ["//auth:t"],
       run = ["echo \"using $TOKEN\"", "exit 3"])"#,
    );
    let err = expect_err(ws.run("//app:a").await, "the target exits 3");
    let msg = format!("{err:#}");
    assert!(
        !msg.contains("extremely-secret-value"),
        "a token echoed by a build step must not reach the failure: {msg}"
    );

    // The engine keeps the log of a failed run in the target's failure slot. A
    // `log.txt` in the sandbox is the driver's own.
    let mut found = false;
    let logs = ["sandbox", "failures"]
        .into_iter()
        .flat_map(|d| walkdir(&ws.engine.home.join(d)));
    for entry in logs {
        if entry.file_name().is_some_and(|n| n == "log.txt") {
            let body = std::fs::read_to_string(&entry).unwrap_or_default();
            if !body.contains("using") {
                continue;
            }
            assert!(
                !body.contains("extremely-secret-value"),
                "a token echoed by a build step must not reach log.txt: {body}"
            );
            assert!(
                body.contains("[redacted]"),
                "the log must show that something was scrubbed: {body}"
            );
            found = true;
        }
    }
    assert!(found, "no log.txt was written, so nothing was asserted");
    Ok(())
}

/// Material shorter than `REDACT_MIN_LEN` is **not** scrubbed. The scrubbing
/// replaces substrings, so to remove `"1"` it would corrupt every number that a
/// build prints.
#[tokio::test]
async fn a_secret_below_the_length_floor_is_documented_as_not_scrubbed() -> anyhow::Result<()> {
    let _guard = EnvVar::set("HEPH_E2E_TINY_TOKEN", "abc");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_TINY_TOKEN"])],
       present = {"env": {"TOKEN": "${heph_e2e_tiny_token}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$TOKEN\" > o.txt"])"#,
    );
    // The material still reaches the target. Only the scrubbing skips it.
    assert_eq!(common::artifact_string(&*ws.run("//app:a").await?), "abc");
    assert_eq!(heph::engine::driver::REDACT_MIN_LEN, 8);
    Ok(())
}

fn walkdir(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out
}

/// A presented file may name another presented file: Google's `external_account`
/// document points at the token file beside it. So heph renders the files in
/// passes until a pass makes no progress.
#[tokio::test]
async fn a_presented_file_can_name_another_presented_file() -> anyhow::Result<()> {
    let _guard = EnvVar::set("HEPH_E2E_CHAIN_TOKEN", "chained");
    let ws = Workspace::new();
    // `adc` sorts before `token`, so a single pass in map order would fail.
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_CHAIN_TOKEN"])],
       present = {"files": {"adc": "points at ${file:token}",
                            "token": "${heph_e2e_chain_token}"},
                  "env":   {"ADC": "${file:adc}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["cat \"$ADC\" > o.txt"])"#,
    );
    let out = common::artifact_string(&*ws.run("//app:a").await?);
    assert!(out.starts_with("points at /"), "{out:?}");
    assert!(out.trim().ends_with("/token"), "{out:?}");
    Ok(())
}

/// The error for a misspelled field in a presented file's template names the
/// field, not a generic "does not resolve". The retry loop must return the real
/// error.
#[tokio::test]
async fn a_bad_field_in_a_presented_file_names_the_field() -> anyhow::Result<()> {
    let _guard = EnvVar::set("HEPH_E2E_TYPO_TOKEN", "v");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_TYPO_TOKEN"])],
       present = {"files": {"f": "${heph_e2e_typo_tokn}"},
                  "env":   {"F": "${file:f}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", run = "true", out = [], cache = False,
       credentials = ["//auth:t"])"#,
    );
    let err = expect_err(ws.run("//app:a").await, "a typo must fail");
    let msg = format!("{err:#}");
    assert!(msg.contains("heph_e2e_typo_tokn"), "{msg}");
    assert!(
        msg.contains("heph_e2e_typo_token"),
        "must name what the source did yield: {msg}"
    );
    Ok(())
}

/// When a presentation fails half-way, heph removes the files it already wrote.
/// Here the first credential's token file is written and the second credential's
/// template fails. The sandbox of the failed run, kept by
/// `--keep-failed-sandboxes`, must hold no `tok`.
#[tokio::test]
async fn a_presentation_failing_half_way_removes_the_files_already_written() -> anyhow::Result<()> {
    let _good = EnvVar::set("HEPH_E2E_HALF_GOOD", "half-way-material");
    let _bad = EnvVar::set("HEPH_E2E_HALF_BAD", "v");
    let ws = Workspace::keeping_failed_sandboxes();
    ws.write_build_file(
        "auth",
        r#"
target(name = "a_good", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_HALF_GOOD"])],
       present = {"files": {"tok": "${heph_e2e_half_good}"},
                  "env":   {"TOK": "${file:tok}"}})
target(name = "z_bad", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_HALF_BAD"])],
       present = {"files": {"f": "${missing}"},
                  "env":   {"F": "${file:f}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", run = "true", out = [], cache = False,
       credentials = ["//auth:a_good", "//auth:z_bad"])"#,
    );
    let err = expect_err(
        ws.run("//app:a").await,
        "the second credential's presentation fails",
    );
    let msg = format!("{err:#}");
    assert!(msg.contains("missing"), "{msg}");

    let sandbox = ws.engine.home.join("sandbox");
    let left: Vec<_> = walkdir(&sandbox)
        .into_iter()
        .filter(|p| p.file_name().is_some_and(|n| n == "tok"))
        .collect();
    assert!(
        left.is_empty(),
        "the first credential's files outlived the failed presentation: {left:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Credentials that depend on themselves
// ---------------------------------------------------------------------------

/// A credential that names itself must **fail**, not hang.
///
/// The guard has to run before anything takes the per-address cell. Otherwise the
/// recursion waits on a lock that it holds itself, and the build hangs with no
/// error. The `timeout` makes a regression fail instead of hanging the suite.
#[tokio::test]
async fn a_credential_that_is_its_own_source_fails_rather_than_hanging() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential", sources = ["//auth:t"],
       present = {"env": {"T": "${token}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", run = "true", out = [], cache = False,
       credentials = ["//auth:t"])"#,
    );
    let res = tokio::time::timeout(std::time::Duration::from_secs(20), ws.run("//app:a"))
        .await
        .expect("a self-referencing credential must fail, not hang");
    let err = expect_err(res, "a cycle must fail");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("credential loop: //auth:t → //auth:t"),
        "must name the loop: {msg}"
    );
    Ok(())
}

/// The same, one hop further out: `a → b → a`.
#[tokio::test]
async fn a_two_credential_cycle_is_named_not_hung() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "a", driver = "auth.credential", sources = ["//auth:b"],
       present = {"env": {"A": "${token}"}})
target(name = "b", driver = "auth.credential", sources = ["//auth:a"],
       present = {"env": {"B": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "x", driver = "bash", run = "true", out = [], cache = False,
       credentials = ["//auth:a"])"#,
    );
    let res = tokio::time::timeout(std::time::Duration::from_secs(20), ws.run("//app:x"))
        .await
        .expect("a two-credential cycle must fail, not hang");
    let err = expect_err(res, "a cycle must fail");
    assert!(
        format!("{err:#}").contains("//auth:a → //auth:b → //auth:a"),
        "{err:#}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// The rest of the source vocabulary
// ---------------------------------------------------------------------------

/// `passthrough` exposes host files **in place**: nothing is copied into the
/// credential store, and the presentation points a variable at the path.
#[tokio::test]
async fn a_passthrough_source_exposes_a_host_path_in_place() -> anyhow::Result<()> {
    let host = tempfile::tempdir().expect("tempdir");
    let cfg = host.path().join("config");
    std::fs::write(&cfg, "vendor session state").expect("write");

    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.passthrough(
           paths = {{"config": "{}"}},
           env   = {{"VENDOR_CONFIG": "${{file:config}}"}})],
       present = {{"env": {{"UNUSED": "${{file:config}}"}}}})"#,
            cfg.display()
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["cat \"$VENDOR_CONFIG\" > o.txt"])"#,
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:a").await?),
        "vendor session state"
    );
    // The host file is still in its place.
    assert!(cfg.exists());
    Ok(())
}

/// A `passthrough` whose path is absent is skipped, not failed. So one chain can
/// hold a `passthrough` for laptops and another source for CI.
#[tokio::test]
async fn a_passthrough_with_a_missing_path_is_skipped() -> anyhow::Result<()> {
    let _guard = EnvVar::set("HEPH_E2E_PT_FALLBACK", "fallback");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [
           heph.auth.passthrough(paths = {"c": "/nonexistent/heph/e2e"},
                                 env = {"T": "never"}),
           heph.auth.env(["HEPH_E2E_PT_FALLBACK"]),
       ],
       present = {"env": {"T": "${heph_e2e_pt_fallback}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:a").await?),
        "fallback"
    );
    Ok(())
}

/// The `generic` OIDC provider reads a token that a CI system already put where
/// heph can find it. It serves every CI system that has no provider of its own.
#[tokio::test]
async fn a_generic_oidc_token_is_read_from_its_file_and_trimmed() -> anyhow::Result<()> {
    let _oidc = GENERIC_OIDC.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let token = dir.path().join("token");
    // CI systems write a trailing newline.
    std::fs::write(&token, "jwt-value\n").expect("write");
    let _guard = EnvVar::set("HEPH_OIDC_TOKEN_FILE", &token.to_string_lossy());

    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.oidc("auth.generic")],
       present = {"env": {"TOK": "${id_token}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$TOK\" > o.txt"])"#,
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:a").await?),
        "jwt-value"
    );
    Ok(())
}

/// A bare `heph.auth.oidc(audience = …)` names no provider, and there is no
/// default. The evaluation of the BUILD file refuses it, whatever the process's
/// environment holds: an identity token set here changes nothing. The error names
/// the form to write and every configured provider, the `gh` plugin's included.
/// Nothing is acquired.
#[tokio::test]
async fn a_bare_oidc_is_refused_at_evaluation_naming_the_providers() -> anyhow::Result<()> {
    let _oidc = GENERIC_OIDC.lock().await;
    let _env = EnvVar::set("HEPH_OIDC_TOKEN", "jwt-from-the-environment");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.oidc(audience = "sts.amazonaws.com")],
       present = {"env": {"TOK": "${id_token}"}})"#,
    );
    let err = expect_err(ws.get_spec("//auth:t").await, "a bare oidc");
    let msg = format!("{err:#}");
    for want in [
        "heph.auth.oidc names no identity-token provider",
        "`heph.auth.oidc(\"auth.generic\", audience = …)`",
        "the providers are auth.generic, gh.actions.",
    ] {
        assert!(msg.contains(want), "{want:?} missing from: {msg}");
    }
    Ok(())
}

/// A fake of the GitHub Actions token endpoint. It answers every request with
/// `{"value": token}` and sends each request's head on the returned channel. The
/// thread outlives the test, blocked on `accept`.
fn actions_endpoint(token: &'static str) -> (u16, std::sync::mpsc::Receiver<String>) {
    actions_endpoint_minting(move || token.to_string())
}

/// As [`actions_endpoint`], answering each request with a token `mint`
/// makes for it.
fn actions_endpoint_minting(
    mint: impl Fn() -> String + Send + 'static,
) -> (u16, std::sync::mpsc::Receiver<String>) {
    use std::io::{BufRead as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let mut head = String::new();
            let mut reader = std::io::BufReader::new(conn.try_clone().expect("clone"));
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let body = format!(r#"{{"value":"{}"}}"#, mint());
            drop(write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ));
            drop(tx.send(head));
        }
    });
    (port, rx)
}

/// `heph.auth.oidc("gh.actions")` is the `http` source of
/// `heph.gh.actions_id_token`: one GET of `$ACTIONS_ID_TOKEN_REQUEST_URL` with
/// the audience appended and the job's bearer. The target sees the token.
/// Nothing of it is written under `<home>/auth`, because material derived from
/// the environment is never persisted.
///
/// The source has its own `when` in place of the one on `GITHUB_ACTIONS`, which
/// other tests of this binary read and which GitHub sets in CI.
#[tokio::test]
async fn oidc_github_actions_maps_to_the_gh_http_source() -> anyhow::Result<()> {
    const TOKEN: &str = "jwt-from-the-actions-endpoint";
    let _job_env = ACTIONS_JOB.lock().await;
    let (port, requests) = actions_endpoint(TOKEN);
    let _job = EnvVar::set("HEPH_E2E_ACTIONS_JOB", "true");
    let _url = EnvVar::set(
        "ACTIONS_ID_TOKEN_REQUEST_URL",
        &format!("http://127.0.0.1:{port}/tok?api-version=2.0"),
    );
    let _bearer = EnvVar::set("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "job-request-bearer");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.oidc("gh.actions", audience = "sts.amazonaws.com",
                                 when = "env:HEPH_E2E_ACTIONS_JOB")],
       present = {"env": {"TOK": "${id_token}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$TOK\" > o.txt"])"#,
    );
    assert_eq!(common::artifact_string(&*ws.run("//app:a").await?), TOKEN);

    let head = requests
        .recv_timeout(std::time::Duration::from_secs(5))
        .context("the endpoint was asked")?;
    let request_line = head.lines().next().unwrap_or_default();
    assert!(
        request_line.starts_with("GET /tok?api-version=2.0&audience=sts.amazonaws.com "),
        "{head}"
    );
    assert!(
        head.lines()
            .any(|l| l.eq_ignore_ascii_case("authorization: Bearer job-request-bearer")),
        "{head}"
    );
    for f in walkdir(&ws.engine.home.join("auth")) {
        let body = std::fs::read(&f).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&body).contains(TOKEN),
            "a token minted from the job's environment must not be written to {}",
            f.display()
        );
    }
    Ok(())
}

/// Held by every test that points `$ACTIONS_ID_TOKEN_REQUEST_*` and
/// `HEPH_E2E_ACTIONS_JOB` at its own endpoint: on threads of one process,
/// two such tests would ask each other's.
static ACTIONS_JOB: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The job environment `heph.gh.actions_id_token` reads, pointed at a
/// loopback endpoint on `port`, restored when the guards drop. Hold
/// [`ACTIONS_JOB`] while they live.
fn actions_job(port: u16) -> [EnvVar; 3] {
    [
        EnvVar::set("HEPH_E2E_ACTIONS_JOB", "true"),
        EnvVar::set(
            "ACTIONS_ID_TOKEN_REQUEST_URL",
            &format!("http://127.0.0.1:{port}/tok?api-version=2.0"),
        ),
        EnvVar::set("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "job-request-bearer"),
    ]
}

/// A JWT whose payload is `claims`. Header and signature are arbitrary:
/// heph parses the claims and never verifies them.
fn jwt(claims: &str) -> String {
    use base64::Engine as _;
    let b = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!(
        "{}.{}.unverified",
        b.encode(r#"{"alg":"RS256"}"#),
        b.encode(claims)
    )
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `//auth:t`, `heph.gh.actions_id_token` gated on `HEPH_E2E_ACTIONS_JOB`,
/// presented as `present`.
fn actions_id_token_workspace(present: &str) -> Workspace {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential",
       sources = [heph.gh.actions_id_token(audience = "sts.amazonaws.com",
                                           when = "env:HEPH_E2E_ACTIONS_JOB")],
       present = {present})"#
        ),
    );
    ws
}

/// One acquire of `//auth:t`, bounded.
async fn acquire_actions_token(
    ws: &Workspace,
) -> anyhow::Result<heph::engine::credential::Acquired> {
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        ws.engine.acquire_credential(
            &ws.engine.new_state(),
            &heph::htaddr::parse_addr("//auth:t")?,
            &heph::engine::credential::Chain::root(),
        ),
    )
    .await?
}

/// The material of `heph.gh.actions_id_token` expires at the `exp` of the JWT that
/// the endpoint answered. It is never persisted, with or without an expiry.
#[tokio::test]
async fn a_gh_id_token_expires_at_its_jwt_exp() -> anyhow::Result<()> {
    let _job_env = ACTIONS_JOB.lock().await;
    let exp = unix_now() + 3600;
    let token = jwt(&format!(
        r#"{{"sub":"repo:o/r:ref:refs/heads/main","exp":{exp}}}"#
    ));
    let minted = token.clone();
    let (port, _requests) = actions_endpoint_minting(move || minted.clone());
    let _job = actions_job(port);
    let ws = actions_id_token_workspace(r#"{"env": {"TOK": "${id_token}"}}"#);

    let got = acquire_actions_token(&ws).await?;
    assert_eq!(got.material.fields.get("id_token"), Some(&token));
    assert_eq!(got.material.expires_at, Some(exp), "the JWT's exp");
    assert!(
        walkdir(&ws.engine.home.join("auth"))
            .iter()
            .all(
                |f| !String::from_utf8_lossy(&std::fs::read(f).unwrap_or_default())
                    .contains(&token)
            ),
        "an expiry must not make env-derived material persistable"
    );
    Ok(())
}

/// A token with no usable `exp` (here an opaque one) is still the credential. It
/// has no expiry, so it is a snapshot. The target gets it.
///
/// The material that the process then holds says why the JWT gave no expiry. So
/// `heph auth explain` predicts a snapshot because there is no expiry, even
/// through a presented file. In the heph crate,
/// `auth_explain_json_has_refresh_and_expiry` and
/// `the_explain_refresh_lines_render_unchanged` test the text and the JSON that
/// explain prints for it.
#[tokio::test]
async fn an_id_token_without_exp_is_a_snapshot_and_says_so() -> anyhow::Result<()> {
    const TOKEN: &str = "an-opaque-token-not-a-jwt";
    let _job_env = ACTIONS_JOB.lock().await;
    let (port, _requests) = actions_endpoint(TOKEN);
    let _job = actions_job(port);
    let ws = actions_id_token_workspace(
        r#"{"env": {"TOK": "${id_token}"}, "files": {"token": "${id_token}"}}"#,
    );

    let got = acquire_actions_token(&ws).await?;
    assert_eq!(
        got.material.fields.get("id_token").map(String::as_str),
        Some(TOKEN)
    );
    assert_eq!(
        got.material.expires_at, None,
        "an opaque token has no expiry"
    );

    let addr = heph::htaddr::parse_addr("//auth:t")?;
    let held = ws
        .engine
        .held_credential(&addr)
        .expect("the acquire left the material in this process");
    assert_eq!(
        held.material.expiry_note,
        Some(hplugin::credential::ExpiryNote::NoJwtExp(
            hplugin::credential::NoJwtExp::NotAJwt
        )),
        "the material names why the JWT gave no expiry"
    );
    let spec = Arc::clone(&ws.engine)
        .get_spec(ws.engine.new_state(), &addr)
        .await?;
    let def = hbuiltins::plugincredential::parse_declaration(&spec)?;
    let source = def.sources.get(held.source_index).expect("the source");
    let plan = ws
        .engine
        .predict_refresh(
            &addr,
            def.presentation_for(source)?,
            &held.material,
            held.acquired_at,
        )
        .await?;
    assert_eq!(
        (plan.mode, plan.reason),
        (
            heph::engine::credential_refresh::RefreshMode::Snapshot,
            Some(heph::engine::credential_refresh::PlanReason::NoExpiry)
        ),
        "no expiry: a snapshot, though a file presents it"
    );

    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$TOK\" > o.txt"])"#,
    );
    assert_eq!(common::artifact_string(&*ws.run("//app:a").await?), TOKEN);
    Ok(())
}

/// During a long run, heph rewrites the web identity token file with a newer
/// id_token before the `exp` of the first one. The endpoint mints a numbered JWT
/// that lives 90s for each request. The target waits for the file to change, up
/// to a limit, and writes both tokens out.
#[tokio::test]
async fn id_token_with_exp_refreshes_the_web_identity_file() -> anyhow::Result<()> {
    let _job_env = ACTIONS_JOB.lock().await;
    let minted = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let counter = minted.clone();
    let (port, _requests) = actions_endpoint_minting(move || {
        let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        jwt(&format!(r#"{{"jti":"{n}","exp":{}}}"#, unix_now() + 90))
    });
    let _job = actions_job(port);
    let ws = actions_id_token_workspace(
        r#"{"files": {"token": "${id_token}"},
                  "helper": {"presenter": "aws", "profile": "ci", "default": True,
                             "role": "arn:aws:iam::222:role/deployer",
                             "session_name": "ci"}}"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], timeout = "5m",
       run = ["f=$(sed -n 's/^web_identity_token_file = //p' \"$AWS_CONFIG_FILE\" | head -n 1)",
              "first=$(cat \"$f\")",
              "i=0",
              "while [ \"$(cat \"$f\")\" = \"$first\" ] && [ $i -lt 180 ]; do sleep 1; i=$((i+1)); done",
              "printf '%s\\n%s\\n' \"$first\" \"$(cat \"$f\")\" > o.txt"])"#,
    );
    let out = common::artifact_string(&*ws.run("//app:a").await?);
    let mut lines = out.lines();
    let (first, second) = (
        lines.next().unwrap_or_default(),
        lines.next().unwrap_or_default(),
    );
    assert_ne!(first, second, "the file was never rewritten: {out}");
    assert!(
        minted.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "the endpoint was asked again"
    );
    Ok(())
}

/// A workspace with the `auth` plugin and `bash`, and no `gh` plugin:
/// `common::Workspace` configures `gh`.
fn workspace_without_gh() -> anyhow::Result<htestkit::Workspace> {
    htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| common::buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(
            heph::pluginexec::Driver::new_bash().with_host_path(),
        ))
        .build()
}

/// The `gh` plugin declares `gh.actions`, a provider of identity tokens. Without
/// the plugin, `heph.auth.oidc("gh.actions")` fails when the BUILD file
/// evaluates, not when CI acquires the token. The error lists the registered
/// providers and says where the plugins are listed.
#[tokio::test]
async fn a_github_actions_oidc_without_the_gh_plugin_is_refused_naming_it() -> anyhow::Result<()> {
    let ws = workspace_without_gh()?;
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.oidc("gh.actions", audience = "x")],
       present = {"env": {"TOK": "${id_token}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$TOK\" > o.txt"])"#,
    );
    let err = expect_err(ws.run("//app:a").await, "no gh plugin");
    let msg = format!("{err:#}");
    for want in [
        "heph.auth.oidc(\"gh.actions\"): `gh.actions` would be the `gh` plugin's, and this \
         workspace configures no plugin `gh` with identity-token providers",
        "`plugins:` in `.hephconfig`",
        "The providers are auth.generic;",
        "`heph tool plugin list`",
    ] {
        assert!(msg.contains(want), "{want:?} missing from: {msg}");
    }
    Ok(())
}

/// `//auth:t` and `//app:a` printing what `//auth:t` presented as `T`: the
/// first source, gated on `when`, presents `selected`; the fallback presents
/// `$HEPH_E2E_CI_FALLBACK`.
fn write_when_chain(ws: &htestkit::Workspace, when: &str) {
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(
    name    = "t",
    driver  = "auth.credential",
    sources = [
        heph.auth.env(["HEPH_E2E_CI_FALLBACK"], when = "{when}",
                      present = {{"env": {{"T": "selected"}}}}),
        heph.auth.env(["HEPH_E2E_CI_FALLBACK"]),
    ],
    present = {{"env": {{"T": "${{heph_e2e_ci_fallback}}"}}}},
)
"#
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
}

/// What `//app:a` printed in a fresh workspace (so no acquisition carries
/// over) whose chain's first source has `when`.
async fn presented_under(when: &str) -> anyhow::Result<String> {
    let ws = Workspace::new();
    write_when_chain(&ws, when);
    Ok(common::artifact_string(&*ws.run("//app:a").await?))
}

/// `ci:gh.actions` asks the detector that the `gh` plugin registers. It holds for
/// `GITHUB_ACTIONS=true`, in any ASCII case. For any other value the chain goes on
/// to the next source. A detector has its plugin's name in front, as every plugin
/// component has, so the local name alone is refused. The error lists
/// `gh.actions`.
#[tokio::test]
async fn ci_gh_actions_asks_the_gh_plugins_detector() -> anyhow::Result<()> {
    let _ci = CI_JOB.lock().await;
    let _fallback = EnvVar::set("HEPH_E2E_CI_FALLBACK", "fallback");
    // The conventional variable plays no part in `ci:<name>`.
    let _conventional = EnvVar::set("CI", "true");
    for (value, want) in [
        (Some("true"), "selected"),
        (Some("TRUE"), "selected"),
        (Some("false"), "fallback"),
        (Some("1"), "fallback"),
        (None, "fallback"),
    ] {
        let _gha = match value {
            Some(v) => EnvVar::set("GITHUB_ACTIONS", v),
            None => EnvVar::unset("GITHUB_ACTIONS"),
        };
        assert_eq!(
            presented_under("ci:gh.actions").await?,
            want,
            "GITHUB_ACTIONS={value:?}"
        );
    }
    for old in ["ci:github_actions", "ci:actions"] {
        let msg = format!(
            "{:#}",
            expect_err(presented_under(old).await, "a local or old detector name")
        );
        let name = old.trim_start_matches("ci:");
        let want = format!("no registered CI detector `{name}` (registered: gh.actions)");
        assert!(msg.contains(&want), "{want:?} missing from: {msg}");
    }
    Ok(())
}

/// When no plugin registers its detector, `ci:gh.actions` is refused, not silently
/// skipped in CI. The refusal comes when a consumer's def resolves the
/// credential, before any probe. It lists the registered detectors and says where
/// the plugins are listed.
#[tokio::test]
async fn ci_gh_actions_without_the_gh_plugin_is_refused_at_parse() -> anyhow::Result<()> {
    let _fallback = EnvVar::set("HEPH_E2E_CI_UNREGISTERED", "x");
    let ws = workspace_without_gh()?;
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_CI_UNREGISTERED"], when = "ci:gh.actions"),
                  heph.auth.env(["HEPH_E2E_CI_UNREGISTERED"])],
       present = {"env": {"T": "${heph_e2e_ci_unregistered}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", run = "true", out = [], cache = False,
       credentials = ["//auth:t"])"#,
    );
    // The consumer's def resolves its credentials and probes nothing.
    let addr = heph::htaddr::parse_addr("//app:a")?;
    let err = expect_err(
        ws.engine
            .clone()
            .get_def(ws.engine.new_state(), &addr)
            .await,
        "an unregistered CI detector",
    );
    let msg = format!("{err:#}");
    for want in [
        "no registered CI detector `gh.actions` (registered: none)",
        "`heph tool plugin list`",
    ] {
        assert!(msg.contains(want), "{want:?} missing from: {msg}");
    }
    Ok(())
}

/// Plain `ci` holds when the conventional variable `CI` is set, not empty and not
/// `false` in any case, or when any registered detector holds.
#[tokio::test]
async fn plain_ci_follows_the_conventional_variable_or_a_detector() -> anyhow::Result<()> {
    let _ci = CI_JOB.lock().await;
    let _fallback = EnvVar::set("HEPH_E2E_CI_FALLBACK", "fallback");
    for (ci, gha, want) in [
        (Some("true"), None, "selected"),
        (Some("1"), None, "selected"),
        (Some("false"), None, "fallback"),
        (Some("FALSE"), None, "fallback"),
        (Some(""), None, "fallback"),
        (None, None, "fallback"),
        // gh's detector says CI where `CI` does not.
        (None, Some("true"), "selected"),
        (Some("false"), Some("true"), "selected"),
    ] {
        let _conventional = match ci {
            Some(v) => EnvVar::set("CI", v),
            None => EnvVar::unset("CI"),
        };
        let _gha = match gha {
            Some(v) => EnvVar::set("GITHUB_ACTIONS", v),
            None => EnvVar::unset("GITHUB_ACTIONS"),
        };
        assert_eq!(
            presented_under("ci").await?,
            want,
            "CI={ci:?} GITHUB_ACTIONS={gha:?}"
        );
    }
    Ok(())
}

/// `heph.gh.cli_token` runs `gh auth token` from its tool and yields a bearer with
/// no expiry. The token reaches the consumer and is never written under
/// `<home>/auth`. The fake `gh` builds the token at run time, so the staged script
/// itself does not hold it.
#[tokio::test]
async fn gh_cli_token_has_no_expiry_and_stays_off_disk() -> anyhow::Result<()> {
    const BIN: &str = "heph-e2e-fake-gh";
    const TOKEN: &str = "gho-token-fromfakegh";
    let ws = Workspace::new();
    ws.write_file(
        "tools/gh.sh",
        "#!/bin/sh\n[ \"$1 $2\" = \"auth token\" ] || exit 3\n\
         a=gho-token-; b=fromfakegh; printf '%s%s\\n' \"$a\" \"$b\"\n",
    );
    ws.write_build_file(
        "tools",
        &format!(
            r#"target(name = "gh", driver = "bash", out = "{BIN}",
       deps = {{"s": "//@heph/fs:file@f=tools/gh.sh"}},
       run = "cp $SRC_S $OUT && chmod +x $OUT")"#
        ),
    );
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential",
       sources = [heph.gh.cli_token(tools = "//tools:gh", bin = "{BIN}")],
       present = {{"env": {{"T": "${{token}}"}}}})"#
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
    assert_eq!(common::artifact_string(&*ws.run("//app:a").await?), TOKEN);
    for f in walkdir(&ws.engine.home.join("auth")) {
        let body = std::fs::read(&f).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&body).contains(TOKEN),
            "material with no expiry must not be written to {}",
            f.display()
        );
    }
    Ok(())
}

/// Held by every test that sets a `CLOUDSDK_*` variable: on threads of one
/// process, one test's value would be another's.
static GCLOUD_CONFIG: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A fake `gcloud` at `//tools:gcloud` that answers the config helper with
/// its own `$<var>` as the access token, and a credential `//auth:t` over
/// `heph.gcp.access_token` from it, with `extra` appended to the call.
/// `//app:a` prints the presented token.
fn write_gcloud_echoing(ws: &Workspace, var: &str, extra: &str) {
    ws.write_file(
        "tools/gcloud.sh",
        &format!(
            "#!/bin/sh\n\
             if [ \"$*\" != 'config config-helper --format=json --min-expiry=15m' ]; then\n\
             echo \"unexpected argv: $*\" >&2; exit 3; fi\n\
             printf '{{\"credential\":{{\"access_token\":\"%s\",\
             \"token_expiry\":\"2099-01-01T00:00:00Z\"}}}}' \"${var}\"\n"
        ),
    );
    ws.write_build_file(
        "tools",
        r#"target(name = "gcloud", driver = "bash", out = "gcloud",
       deps = {"s": "//@heph/fs:file@f=tools/gcloud.sh"},
       run = "cp $SRC_S $OUT && chmod +x $OUT")"#,
    );
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential",
       sources = [heph.gcp.access_token(tools = "//tools:gcloud",
                                        present = {{"env": {{"T": "${{token}}"}}}}{extra})])"#
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
}

/// `heph.gcp.access_token` with no `pass_env` hands gcloud the host's
/// `CLOUDSDK_CONFIG` by default, so the configuration the user's shell
/// selects is the one the command reads.
#[tokio::test]
async fn gcp_access_token_passes_the_hosts_gcloud_config_by_default() -> anyhow::Result<()> {
    const DIR: &str = "/heph-e2e/selected-gcloud-config";
    let _lock = GCLOUD_CONFIG.lock().await;
    let _guard = EnvVar::set("CLOUDSDK_CONFIG", DIR);
    let ws = Workspace::new();
    write_gcloud_echoing(&ws, "CLOUDSDK_CONFIG", "");
    assert_eq!(common::artifact_string(&*ws.run("//app:a").await?), DIR);
    Ok(())
}

/// The default `pass_env` also hands gcloud the host's
/// `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`. It names the credentials file that
/// `google-github-actions/auth` writes, so CI needs no `gcloud auth login
/// --cred-file` step before heph runs.
#[tokio::test]
async fn gcp_access_token_passes_the_hosts_credential_file_override_by_default()
-> anyhow::Result<()> {
    const FILE: &str = "/heph-e2e/gha-creds.json";
    let _lock = GCLOUD_CONFIG.lock().await;
    let _guard = EnvVar::set("CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE", FILE);
    let ws = Workspace::new();
    write_gcloud_echoing(&ws, "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE", "");
    assert_eq!(common::artifact_string(&*ws.run("//app:a").await?), FILE);
    Ok(())
}

/// `pass_env = []` opts out: neither the host's `CLOUDSDK_CONFIG` nor its
/// `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE` reaches gcloud, so the fake
/// echoes an empty one as the token.
#[tokio::test]
async fn gcp_access_token_with_an_empty_pass_env_passes_nothing() -> anyhow::Result<()> {
    let _lock = GCLOUD_CONFIG.lock().await;
    let _config = EnvVar::set("CLOUDSDK_CONFIG", "/heph-e2e/selected-gcloud-config");
    let _file = EnvVar::set(
        "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE",
        "/heph-e2e/gha-creds.json",
    );
    for var in ["CLOUDSDK_CONFIG", "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE"] {
        let ws = Workspace::new();
        write_gcloud_echoing(&ws, var, ", pass_env = []");
        assert_eq!(
            common::artifact_string(&*ws.run("//app:a").await?),
            "",
            "{var}"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The helper presentations
// ---------------------------------------------------------------------------

/// A target that copies a file the credential presented to an output. A test
/// cannot read the file itself, because the sandbox is gone after the run.
fn cat_target(var: &str) -> String {
    format!(
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["cat \"${var}\" > o.txt"])"#
    )
}

/// The AWS credential-process presentation writes a config file naming the helper
/// and points `AWS_CONFIG_FILE` at it.
#[tokio::test]
async fn the_aws_helper_writes_a_config_naming_the_callback() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"a\":\"aws-material\",\"s\":\"x\"}'"],
           fields = {"access_key_id": "a", "secret_access_key": "s"})],
       present = heph.aws.process())"#,
    );
    ws.write_build_file("app", &cat_target("AWS_CONFIG_FILE"));
    let cfg = common::artifact_string(&*ws.run("//app:a").await?);
    assert!(cfg.contains("[default]"), "{cfg}");
    assert!(cfg.contains("credential_process = "), "{cfg}");
    assert!(cfg.contains("__auth-helper aws"), "{cfg}");
    assert!(
        cfg.contains("--socket ") && cfg.contains("--token "),
        "the callback must name the run's socket: {cfg}"
    );
    Ok(())
}

/// When a target has one AWS credential, that credential is also the default
/// profile, even if it names a profile. A tool that names none (`aws ecr
/// get-login-password`, a kubeconfig's `aws eks get-token`) then reaches it with
/// no `default = True`.
#[tokio::test]
async fn one_aws_credential_is_the_default_profile() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "ecr", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"a\":\"ecr-material\",\"s\":\"x\"}'"],
           fields = {"access_key_id": "a", "secret_access_key": "s"})],
       present = {"helper": {"presenter": "aws", "profile": "ecr"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:ecr"],
       run = ["cat \"$AWS_CONFIG_FILE\" > o.txt",
              "test \"$AWS_PROFILE\" = default"])"#,
    );
    let cfg = common::artifact_string(&*ws.run("//app:a").await?);
    let sections: Vec<&str> = cfg.lines().filter(|l| l.starts_with('[')).collect();
    assert_eq!(sections, ["[default]", "[profile ecr]"], "{cfg}");
    let helpers: Vec<&str> = cfg
        .lines()
        .filter(|l| l.starts_with("credential_process = "))
        .collect();
    assert_eq!(helpers.len(), 2, "{cfg}");
    assert_eq!(
        helpers.first(),
        helpers.last(),
        "one section under two names: {cfg}"
    );
    Ok(())
}

/// Two AWS accounts on one target: each credential is a profile in the one config
/// file that the target sees. With a file each, both would set `AWS_CONFIG_FILE`
/// and the run would be refused. A web identity is a profile in the same file, so
/// a target with two accounts works under OIDC in CI too.
#[tokio::test]
async fn two_aws_credentials_are_two_profiles_in_one_config() -> anyhow::Result<()> {
    let _guard2 = EnvVar::set("HEPH_E2E_AWS_JWT", "jwt-material");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "ecr", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"a\":\"ecr-material\",\"s\":\"x\"}'"],
           fields = {"access_key_id": "a", "secret_access_key": "s"})],
       present = heph.aws.process(profile = "ecr"))
target(name = "env", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_AWS_JWT"])],
       present = {"files": {"token": "${heph_e2e_aws_jwt}"},
                  "helper": {"presenter": "aws", "profile": "env", "default": True,
                             "role": "arn:aws:iam::222:role/deployer",
                             "session_name": "ci"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:ecr", "//auth:env"],
       run = ["cat \"$AWS_CONFIG_FILE\" > o.txt",
              "test \"$AWS_PROFILE\" = default",
              "test -f \"$AWS_SHARED_CREDENTIALS_FILE\"",
              "test ! -s \"$AWS_SHARED_CREDENTIALS_FILE\"",
              "test \"$(dirname \"$AWS_SHARED_CREDENTIALS_FILE\")\" = \"$(dirname \"$AWS_CONFIG_FILE\")\"",
              "tok=$(sed -n 's/^web_identity_token_file = //p' o.txt | head -n 1)",
              "test \"$(cat \"$tok\")\" = jwt-material"])"#,
    );
    let cfg = common::artifact_string(&*ws.run("//app:a").await?);
    let sections: Vec<&str> = cfg.lines().filter(|l| l.starts_with('[')).collect();
    assert_eq!(
        sections,
        ["[default]", "[profile ecr]", "[profile env]"],
        "{cfg}"
    );
    // Each section under its credential's address.
    let comments: Vec<&str> = cfg.lines().filter(|l| l.starts_with('#')).collect();
    assert_eq!(
        comments,
        ["# //auth:env", "# //auth:ecr", "# //auth:env"],
        "{cfg}"
    );
    // A section's body: from its header to the next comment or header.
    let section = |header: &str| {
        cfg.split(header)
            .nth(1)
            .and_then(|s| s.split(['[', '#']).next())
            .unwrap_or_default()
    };
    let ecr = section("[profile ecr]");
    assert!(ecr.contains("credential_process = "), "{cfg}");
    assert!(ecr.contains("__auth-helper aws --socket "), "{cfg}");
    // `default = True`: the same section under both names.
    let default = section("[default]");
    let env = section("[profile env]");
    assert_eq!(default, env, "{cfg}");
    assert!(
        env.contains("role_arn = arn:aws:iam::222:role/deployer"),
        "{cfg}"
    );
    assert!(env.contains("role_session_name = ci"), "{cfg}");
    assert!(
        !env.contains("credential_process"),
        "a web identity is not a callback: {cfg}"
    );
    Ok(())
}

/// Two credentials claiming one AWS profile are refused when the target's
/// credentials are resolved, naming both, before anything is acquired.
#[tokio::test]
async fn two_aws_credentials_claiming_one_profile_are_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "a", driver = "auth.credential",
       sources = [heph.auth.exec(["false"], fields = {"access_key_id": "a", "secret_access_key": "s"})],
       present = heph.aws.process(profile = "shared"))
target(name = "b", driver = "auth.credential",
       sources = [heph.auth.exec(["false"], fields = {"access_key_id": "a", "secret_access_key": "s"})],
       present = heph.aws.process(profile = "shared"))
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "x", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:a", "//auth:b"], run = ["true > o.txt"])"#,
    );
    let err = expect_err(ws.run("//app:x").await, "one profile, two credentials");
    let msg = format!("{err:#}");
    assert!(msg.contains("AWS profile `shared`"), "{msg}");
    assert!(
        msg.contains("//auth:a") && msg.contains("//auth:b"),
        "{msg}"
    );
    Ok(())
}

/// `heph.azure.workload` is Azure's federated credential: the token as a
/// `0600` file named by `AZURE_FEDERATED_TOKEN_FILE`, with the client and
/// tenant ids the author passed, verbatim, beside it. The test calls the azure
/// plugin's function over the plugin protocol, as a loaded library's is called.
#[tokio::test]
async fn azure_workload_presents_token_file_and_ids() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"t\":\"jwt-material\"}'"],
           fields = {"id_token": "t"})],
       present = heph.azure.workload(client_id = "client-123", tenant_id = "tenant-456"))
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"],
       run = ["f=\"$AZURE_FEDERATED_TOKEN_FILE\"",
              "printf '%s\n%s\n%s\n%s\n' \"$AZURE_CLIENT_ID\" \"$AZURE_TENANT_ID\" \"$(cat \"$f\")\" \"$(ls -l \"$f\" | cut -c1-10)\" > o.txt"])"#,
    );
    let out = common::artifact_string(&*ws.run("//app:a").await?);
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        ["client-123", "tenant-456", "jwt-material", "-rw-------"],
        "{out}"
    );
    Ok(())
}

/// An `exec` source's `env` reaches its command, with `${workspace}` as the
/// workspace root. So a repository can commit the AWS config that its credential
/// command reads, and no user has to write one into `~/.aws`.
#[tokio::test]
async fn an_exec_source_env_reaches_its_command_with_the_workspace_root() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let cfg = ws.dir.path().join("tools/aws/config");
    std::fs::create_dir_all(cfg.parent().context("parent")?)?;
    std::fs::write(&cfg, "[sso-session corp]\n")?;
    ws.write_build_file(
        "auth",
        r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"t\":\"%s\"}' \"$AWS_CONFIG_FILE\""],
           fields = {"token": "t"},
           env = {"AWS_CONFIG_FILE": "${workspace}/tools/aws/config"})],
       present = {"env": {"CFG": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$CFG\" > o.txt"])"#,
    );
    let got = common::artifact_string(&*ws.run("//app:a").await?);
    assert_eq!(
        std::fs::canonicalize(&got).with_context(|| format!("{got:?} names a real file"))?,
        std::fs::canonicalize(&cfg)?,
        "the command saw the workspace's config"
    );
    Ok(())
}

/// If an `exec` source's `env` and a credential presented to its command set the
/// same variable, the source is refused, as two such credentials on a target are.
/// Here the `aws` helper presents `AWS_CONFIG_FILE`, and the source already points
/// it at another file.
#[tokio::test]
async fn an_exec_source_env_colliding_with_a_credential_it_names_is_refused() -> anyhow::Result<()>
{
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "aws", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"a\":\"src-material\",\"s\":\"x\"}'"],
           fields = {"access_key_id": "a", "secret_access_key": "s"})],
       present = heph.aws.process())
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo '{\"t\":\"x\"}'"],
           fields = {"token": "t"},
           env = {"AWS_CONFIG_FILE": "x"},
           credentials = ["//auth:aws"])],
       present = {"env": {"CFG": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["true > o.txt"])"#,
    );
    let err = expect_err(ws.run("//app:a").await, "the source's env collides");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("credential //auth:aws presents `AWS_CONFIG_FILE`, but this source's `env` already sets it"),
        "{msg}"
    );
    Ok(())
}

/// The GCP helper writes an `external_account` document whose
/// `credential_source.executable` names the callback. It also sets the opt-in
/// variable without which no Google SDK runs an executable credential source.
#[tokio::test]
async fn the_gcp_helper_writes_an_executable_sourced_external_account() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf gcp-material"])],
       present = {"helper": {"presenter": "gcp",
                             "audience": "//iam.googleapis.com/projects/1/x",
                             "impersonate": "d@p.iam.gserviceaccount.com"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"],
       run = ["cat \"$GOOGLE_APPLICATION_CREDENTIALS\" > o.txt",
              "test \"$GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES\" = 1",
              "test -n \"$CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE\""])"#,
    );
    let doc: serde_json::Value =
        serde_json::from_str(&common::artifact_string(&*ws.run("//app:a").await?))
            .expect("valid json");
    assert_eq!(doc["type"], "external_account");
    assert_eq!(doc["audience"], "//iam.googleapis.com/projects/1/x");
    let cmd = doc["credential_source"]["executable"]["command"]
        .as_str()
        .expect("a command");
    assert!(cmd.contains("__auth-helper gcp"), "{cmd}");
    assert!(
        doc["service_account_impersonation_url"]
            .as_str()
            .is_some_and(|u| u.contains("d@p.iam.gserviceaccount.com")),
        "{doc}"
    );
    Ok(())
}

/// The Docker helper writes a `credHelpers` config and a
/// `docker-credential-heph-<id>` shim for each credential, and puts the shim's
/// directory on `PATH`. No other presentation changes `PATH`. This one does
/// because Docker finds a helper by the name of its executable.
#[tokio::test]
async fn the_docker_helper_writes_a_shim_and_puts_it_on_path() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf registry-material"])],
       present = heph.oci.docker(["ghcr.io"], username = "x-access-token"))"#,
    );
    let shim = hplugin::credential::credential_shim("docker-credential-heph", "//auth:t");
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"],
       run = ["cat \"$DOCKER_CONFIG/config.json\" > o.txt",
              # resolvable by name, and executable
              "command -v {shim} > /dev/null",
              "test -x \"$(command -v {shim})\""])"#
        ),
    );
    let doc: serde_json::Value =
        serde_json::from_str(&common::artifact_string(&*ws.run("//app:a").await?))
            .expect("valid json");
    assert_eq!(
        doc["credHelpers"]["ghcr.io"],
        hplugin::credential::credential_shim("heph", "//auth:t")
    );
    Ok(())
}

/// Two credentials presented through `oci.docker` for different registries reach
/// the consumer as one `DOCKER_CONFIG`, whose `credHelpers` names both. Docker
/// reads one config, which can hold any number of registries (for example, to pull
/// from GHCR and push to ECR).
#[tokio::test]
async fn two_docker_credentials_for_two_registries_share_one_config() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "ghcr", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf ghcr-material"])],
       present = heph.oci.docker(["ghcr.io"], username = "x-access-token"))
target(name = "ecr", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf ecr-material"])],
       present = heph.oci.docker(["123456789012.dkr.ecr.eu-west-1.amazonaws.com"],
                                 username = "AWS"))
"#,
    );
    let shim = |addr| hplugin::credential::credential_shim("docker-credential-heph", addr);
    let (ghcr_shim, ecr_shim) = (shim("//auth:ghcr"), shim("//auth:ecr"));
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:ghcr", "//auth:ecr"],
       run = ["cat \"$DOCKER_CONFIG/config.json\" > o.txt",
              # each credential's own shim, both on PATH
              "test -x \"$(command -v {ghcr_shim})\"",
              "test -x \"$(command -v {ecr_shim})\""])"#
        ),
    );
    let doc: serde_json::Value =
        serde_json::from_str(&common::artifact_string(&*ws.run("//app:a").await?))
            .expect("valid json");
    let helper = |addr| hplugin::credential::credential_shim("heph", addr);
    assert_eq!(
        doc,
        serde_json::json!({"credHelpers": {
            "ghcr.io": helper("//auth:ghcr"),
            "123456789012.dkr.ecr.eu-west-1.amazonaws.com": helper("//auth:ecr"),
        }}),
    );
    Ok(())
}

/// Two credentials that present the same registry are refused: Docker asks one
/// helper for a registry, and nothing says which of the two identities must
/// answer. The error names both credentials and the registry.
#[tokio::test]
async fn two_docker_credentials_for_one_registry_are_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "ci", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf ci-material"])],
       present = heph.oci.docker(["ghcr.io", "quay.io"], username = "u"))
target(name = "dev", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf dev-material"])],
       present = heph.oci.docker(["https://GHCR.io/"], username = "u"))
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", run = "true", cache = False,
       credentials = ["//auth:ci", "//auth:dev"])"#,
    );
    let err = match ws.run("//app:a").await {
        Ok(_) => panic!("one registry from two credentials must be refused"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("declares both //auth:ci and //auth:dev"),
        "{err}"
    );
    assert!(err.contains("`ghcr.io`"), "{err}");
    Ok(())
}

/// A token-only source (`bearer`) for a registry.
const BEARER_SOURCE: &str = r#"heph.auth.exec(
           ["sh", "-c", "printf '{\"token\":\"ya29-material\"}'"],
           fields = {"token": "token"})"#;

/// The socket and token a helper shim (`exec '<exe>' '__auth-helper' … '--socket'
/// '<path>' '--token' '<token>' "$@"`) names.
fn shim_args(script: &str) -> anyhow::Result<(std::path::PathBuf, String)> {
    let words: Vec<&str> = script
        .split_whitespace()
        .map(|w| w.trim_matches('\''))
        .collect();
    let after = |flag: &str| {
        words
            .iter()
            .position(|w| *w == flag)
            .and_then(|i| words.get(i + 1))
            .map(|w| (*w).to_string())
            .with_context(|| format!("no {flag} in the shim {script:?}"))
    };
    Ok((
        std::path::PathBuf::from(after("--socket")?),
        after("--token")?,
    ))
}

/// The contents of `path` once it exists, within a minute.
async fn wait_for(path: &std::path::Path) -> anyhow::Result<String> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        if let Ok(s) = std::fs::read_to_string(path) {
            return Ok(s);
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A bearer token presented with `username` reaches Docker, and so the registry,
/// as basic auth under that name.
///
/// The shim calls the current executable, which here is this test binary, so it
/// cannot run in process. Instead the consumer publishes its shim and waits, and
/// the test asks the socket of the run as `heph __auth-helper oci.docker` does.
#[tokio::test(flavor = "multi_thread")]
async fn a_bearer_token_answers_docker_under_the_configured_username() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let shim = ws.dir.path().join("shim.txt");
    let go = ws.dir.path().join("go");
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential",
       sources = [{BEARER_SOURCE}],
       present = heph.oci.docker(["registry.example"], username = "oauth2accesstoken"))"#
        ),
    );
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "a", driver = "bash", out = [], cache = False,
       credentials = ["//auth:t"],
       run = ["""IFS=:
for d in $PATH; do
  for f in "$d"/docker-credential-heph*; do
    if [ -x "$f" ]; then cat "$f" > '{shim}.tmp' && mv '{shim}.tmp' '{shim}'; break 2; fi
  done
done
i=0; while [ ! -e '{go}' ] && [ "$i" -lt 600 ]; do sleep 0.1; i=$((i+1)); done"""])"#,
            shim = shim.display(),
            go = go.display(),
        ),
    );
    let asked = async {
        let script = wait_for(&shim).await;
        let answer = async {
            let (socket, token) = shim_args(&script?)?;
            tokio::task::spawn_blocking(move || {
                heph::engine::credential_socket::ask(
                    &socket,
                    &token,
                    "oci.docker",
                    Some("get"),
                    &b"registry.example\n"[..],
                )
            })
            .await?
        }
        .await;
        std::fs::write(&go, b"").context("release the consumer")?;
        answer
    };
    let (run, answer) = tokio::join!(ws.run("//app:a"), asked);
    run?;
    let doc: serde_json::Value = serde_json::from_slice(&answer?).context("the helper's answer")?;
    assert_eq!(
        doc,
        serde_json::json!({
            "ServerURL": "registry.example",
            "Username": "oauth2accesstoken",
            "Secret": "ya29-material",
        })
    );
    Ok(())
}

/// The same bearer token without `username` is refused before anything runs. The
/// declaration then accepts only basic material, and the error says what to set.
#[tokio::test]
async fn a_bearer_token_to_docker_without_a_username_is_refused_before_the_run()
-> anyhow::Result<()> {
    let ws = Workspace::new();
    let ran = ws.dir.path().join("ran");
    let acquired = ws.dir.path().join("acquired");
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(
           ["sh", "-c", "touch '{acquired}'; printf '{{\"token\":\"ya29-material\"}}'"],
           fields = {{"token": "token"}})],
       present = heph.oci.docker(["registry.example"]))"#,
            acquired = acquired.display(),
        ),
    );
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "a", driver = "bash", out = [], cache = False,
       credentials = ["//auth:t"], run = ["touch '{ran}'"])"#,
            ran = ran.display(),
        ),
    );
    let err = format!("{:#}", expect_err(ws.run("//app:a").await, "refused"));
    for want in [
        "`oci.docker` needs `username`",
        "it accepts basic",
        "username = \"…\"",
        "oauth2accesstoken",
    ] {
        assert!(err.contains(want), "want {want:?}: {err}");
    }
    assert!(!err.contains("ya29-material"), "{err}");
    assert!(
        !acquired.exists(),
        "the source ran: refused at acquire, not at parse"
    );
    assert!(!ran.exists(), "the consumer ran before the refusal");
    Ok(())
}

/// The git helper is set only through `GIT_CONFIG_*`, so heph writes no gitconfig
/// and never changes the developer's own.
#[tokio::test]
async fn the_git_helper_is_environment_only() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf git-material"])],
       present = heph.gh.git(["git.corp.example"]))"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"],
       run = ["printf '%s|%s|%s' \"$GIT_CONFIG_COUNT\" \"$GIT_CONFIG_KEY_0\" \"$GIT_CONFIG_VALUE_0\" > o.txt"])"#,
    );
    let out = common::artifact_string(&*ws.run("//app:a").await?);
    let parts: Vec<&str> = out.split('|').collect();
    assert_eq!(parts.first().copied(), Some("1"), "{out}");
    assert_eq!(
        parts.get(1).copied(),
        Some("credential.https://git.corp.example.helper"),
        "{out}"
    );
    let value = parts.get(2).copied().unwrap_or_default();
    assert!(
        value.starts_with('!'),
        "a git helper argv is `!<cmd>`: {out}"
    );
    assert!(value.contains("__auth-helper gh.git"), "{out}");
    Ok(())
}

/// Two credentials presented through `gh.git` for two hosts (github.com and a
/// GitHub Enterprise host) reach one consumer as one indexed `GIT_CONFIG_*`
/// set. git reads one count, so the hosts are merged, in host order. Each host
/// points at the helper of its own credential.
#[tokio::test]
async fn two_git_credentials_for_two_hosts_share_one_git_config() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "dotcom", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf dotcom-material"])],
       present = heph.gh.git(["github.com"]))
target(name = "ghe", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf ghe-material"])],
       present = heph.gh.git(["ghe.corp.example"]))
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:dotcom", "//auth:ghe"],
       run = ["printf '%s|%s|%s|%s|%s' \"$GIT_CONFIG_COUNT\" \"$GIT_CONFIG_KEY_0\" \"$GIT_CONFIG_VALUE_0\" \"$GIT_CONFIG_KEY_1\" \"$GIT_CONFIG_VALUE_1\" > o.txt"])"#,
    );
    let out = common::artifact_string(&*ws.run("//app:a").await?);
    let parts: Vec<&str> = out.split('|').collect();
    assert_eq!(parts.len(), 5, "{out}");
    assert_eq!(parts[0], "2", "{out}");
    assert_eq!(
        parts[1], "credential.https://ghe.corp.example.helper",
        "{out}"
    );
    assert_eq!(parts[3], "credential.https://github.com.helper", "{out}");
    for value in [parts[2], parts[4]] {
        assert!(value.starts_with('!'), "{out}");
        assert!(value.contains("__auth-helper gh.git"), "{out}");
    }
    assert_ne!(
        parts[2], parts[4],
        "each host calls back for its own credential: {out}"
    );
    Ok(())
}

/// Two credentials that present the same host are refused: git asks one helper
/// for a host, and nothing says which of the two identities must answer. The
/// error names both credentials and the host.
#[tokio::test]
async fn two_git_credentials_for_one_host_are_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "ci", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf ci-material"])],
       present = heph.gh.git(["github.com", "ghe.corp.example"]))
target(name = "dev", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf dev-material"])],
       present = heph.gh.git(["GitHub.com"]))
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", run = "true", cache = False,
       credentials = ["//auth:ci", "//auth:dev"])"#,
    );
    let err = match ws.run("//app:a").await {
        Ok(_) => panic!("one host from two credentials must be refused"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("declares both //auth:ci and //auth:dev"),
        "{err}"
    );
    assert!(err.contains("`github.com`"), "{err}");
    Ok(())
}

/// The `k8s.kubernetes` presenter writes no document of its own. The author writes
/// a template of the kubeconfig and places the callback with `${helper:command}`
/// and `${helper:args}`.
#[tokio::test]
async fn the_kubernetes_helper_places_the_callback_in_the_authors_document() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf k8s-material"])],
       present = {"helper": "k8s.kubernetes",
                  "files":  {"kubeconfig": "command: ${helper:command}\nargs: ${helper:args}\n"},
                  "env":    {"KUBECONFIG": "${file:kubeconfig}"}})"#,
    );
    ws.write_build_file("app", &cat_target("KUBECONFIG"));
    let out = common::artifact_string(&*ws.run("//app:a").await?);
    assert!(out.starts_with("command: /"), "an absolute path: {out}");
    assert!(out.contains("__auth-helper"), "{out}");
    assert!(out.contains("kubernetes"), "{out}");
    assert!(out.contains("--socket"), "{out}");
    Ok(())
}

/// Two credentials presented through `heph.k8s.exec_credential` (the users of two
/// clusters) reach one consumer as one kubeconfig, in the presenter's own
/// subdirectory. It holds only the two users, and the `exec` of each asks heph for
/// its own credential. `KUBECONFIG` names the file, so a target adds its clusters
/// with `KUBECONFIG=$KUBECONFIG:clusters.yaml`.
#[tokio::test]
async fn two_kubernetes_credentials_share_one_kubeconfig() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "staging", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf staging-token"], kind = "bearer")],
       present = heph.k8s.exec_credential(user = "staging-deployer"))
target(name = "prod", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf prod-token"], kind = "bearer")],
       present = heph.k8s.exec_credential(user = "prod-deployer"))
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:staging", "//auth:prod"],
       run = ["printf '%s\n' \"$KUBECONFIG\" > o.txt", "cat \"$KUBECONFIG\" >> o.txt"])"#,
    );
    let out = common::artifact_string(&*ws.run("//app:a").await?);
    let (path, body) = out.split_once('\n').context("a path line")?;
    assert!(
        path.starts_with('/') && path.ends_with("/kubernetes/kubeconfig") && !path.contains(':'),
        "one absolute path, in the presenter's subdirectory: {path}"
    );
    let doc: serde_json::Value = serde_json::from_str(body).context("a JSON kubeconfig")?;
    assert_eq!(doc["apiVersion"], "v1", "{doc}");
    assert_eq!(doc["kind"], "Config", "{doc}");
    assert!(doc.get("clusters").is_none() && doc.get("contexts").is_none());
    let users = doc["users"].as_array().context("a users list")?;
    let names: Vec<&str> = users.iter().filter_map(|u| u["name"].as_str()).collect();
    assert_eq!(names, ["prod-deployer", "staging-deployer"], "{doc}");
    let mut argvs = Vec::new();
    for u in users {
        let exec = &u["user"]["exec"];
        assert_eq!(exec["apiVersion"], "client.authentication.k8s.io/v1beta1");
        assert_eq!(exec["interactiveMode"], "Never");
        assert!(
            exec["command"].as_str().is_some_and(|c| c.starts_with('/')),
            "an absolute path: {exec}"
        );
        let args: Vec<&str> = exec["args"]
            .as_array()
            .context("an args list")?
            .iter()
            .filter_map(|a| a.as_str())
            .collect();
        assert!(args.contains(&"__auth-helper"), "{exec}");
        assert!(args.contains(&"k8s.kubernetes"), "{exec}");
        assert!(args.contains(&"--socket"), "{exec}");
        argvs.push(args);
    }
    assert_ne!(
        argvs[0], argvs[1],
        "each user calls back for its own credential: {doc}"
    );
    Ok(())
}

/// Two credentials that present the same kubeconfig user are refused: kubectl
/// takes the first definition of a name, and nothing says which of the two
/// identities must answer. The error comes before anything is acquired, and names
/// both credentials and the user.
#[tokio::test]
async fn two_kubernetes_credentials_for_one_user_are_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "ci", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf ci-token"], kind = "bearer")],
       present = heph.k8s.exec_credential(user = "deployer"))
target(name = "dev", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf dev-token"], kind = "bearer")],
       present = heph.k8s.exec_credential(user = "deployer"))
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", run = "true", cache = False,
       credentials = ["//auth:ci", "//auth:dev"])"#,
    );
    let err = match ws.run("//app:a").await {
        Ok(_) => panic!("one user from two credentials must be refused"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("declares both //auth:ci and //auth:dev"),
        "{err}"
    );
    assert!(err.contains("kubeconfig user `deployer`"), "{err}");
    Ok(())
}

/// A credential whose material has no expiry and no `ttl` is never written to
/// disk. Nothing would ever delete a long-lived API token from `<home>/auth/`.
#[tokio::test]
async fn material_with_no_expiry_is_never_left_at_rest() -> anyhow::Result<()> {
    let _guard = EnvVar::set("HEPH_E2E_UNBOUNDED", "no-expiry-token");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_UNBOUNDED"])],
       present = {"env": {"T": "${heph_e2e_unbounded}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:a").await?),
        "no-expiry-token"
    );

    let auth_dir = ws.engine.home.join("auth");
    for f in walkdir(&auth_dir) {
        let body = std::fs::read(&f).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&body).contains("no-expiry-token"),
            "unbounded material must not be written to {}",
            f.display()
        );
    }
    Ok(())
}

/// A target used as a credential source must be `cache = False`: its outputs are
/// material, and heph writes the outputs of a cacheable target to the local cache
/// and pushes them to the shared remote. The resolution of the credential checks
/// this.
#[tokio::test]
async fn a_cacheable_producer_is_refused_as_a_credential_source() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "fetch", driver = "bash", out = {"credential": "cred.json"},
       run = ["printf '{\"token\":\"abc\"}' > cred.json"])
target(name = "t", driver = "auth.credential", sources = ["//auth:fetch"],
       present = {"env": {"T": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
    let err = expect_err(
        ws.run("//app:a").await,
        "a cacheable credential source must be refused",
    );
    let msg = format!("{err:#}");
    assert!(msg.contains("cache = False"), "{msg}");
    assert!(msg.contains("shared remote"), "must say why: {msg}");
    Ok(())
}

/// A source can be a target, which runs as any other target does. heph reads its
/// `credential` output group as JSON into fields. The name of the group is fixed.
#[tokio::test]
async fn a_target_source_yields_its_credential_group_as_fields() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "fetch", driver = "bash", cache = False,
       out = {"credential": "cred.json"},
       run = ["printf '{\"token\":\"from-a-target\",\"expires_in\":600}' > cred.json"])
target(name = "t", driver = "auth.credential", sources = ["//auth:fetch"],
       present = {"env": {"T": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:a").await?),
        "from-a-target"
    );
    Ok(())
}

/// A credential whose source is another credential is a delegation: it takes the
/// material of that one and applies its own presentation. It has no syntax of its
/// own, because the driver of the referenced target decides.
#[tokio::test]
async fn a_credential_can_delegate_to_another() -> anyhow::Result<()> {
    let _guard = EnvVar::set("HEPH_E2E_ROOT_TOKEN", "root-material");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "root", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_ROOT_TOKEN"])],
       present = {"env": {"ROOT": "${heph_e2e_root_token}"}})
target(name = "derived", driver = "auth.credential", sources = ["//auth:root"],
       present = {"env": {"DERIVED": "${heph_e2e_root_token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:derived"],
       run = ["printf '%s|%s' \"$DERIVED\" \"${ROOT:-unset}\" > o.txt"])"#,
    );
    // The consumer gets only the presentation of the delegating credential. A
    // delegation takes the material, not the parent's variable names.
    assert_eq!(
        common::artifact_string(&*ws.run("//app:a").await?),
        "root-material|unset"
    );
    Ok(())
}

/// A source that runs the command of a secret manager has to authenticate to that
/// secret manager. It names credentials as a target does, and heph presents them
/// to the command in the same way.
#[tokio::test]
async fn a_source_can_declare_its_own_credentials() -> anyhow::Result<()> {
    let _guard = EnvVar::set("HEPH_E2E_VAULT_TOKEN", "vault-login");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "vault", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_VAULT_TOKEN"])],
       present = {"env": {"VAULT_TOKEN": "${heph_e2e_vault_token}"}})

# The acquire command prints whatever identity it was handed, which is exactly
# what a real `vault read` does with the token it was given.
target(name = "cf", driver = "auth.credential",
       sources = [heph.auth.exec(
           ["sh", "-c", "printf '{\"token\":\"scoped-for-%s\"}' \"$VAULT_TOKEN\""],
           fields = {"token": "token"},
           credentials = ["//auth:vault"])],
       present = {"env": {"CF": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:cf"], run = ["printf '%s' \"$CF\" > o.txt"])"#,
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:a").await?),
        "scoped-for-vault-login"
    );
    Ok(())
}

/// An `exec` source counting its runs in `counter`, yielding `{"token": token}`
/// and presented as `var`. The `ttl` gives it an expiry, without which the
/// store files nothing.
fn counting_credential(name: &str, counter: &std::path::Path, token: &str, var: &str) -> String {
    format!(
        r#"target(name = "{name}", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> {c}; printf '{{\"token\":\"{token}\"}}'"],
           fields = {{"token": "token"}})],
       ttl = "10m",
       present = {{"env": {{"{var}": "${{token}}"}}}})
"#,
        c = counter.display()
    )
}

/// The keys of the store entries filed for `addr`, sorted.
fn store_keys_of(ws: &Workspace, addr: &str) -> anyhow::Result<Vec<String>> {
    let store = ws.engine.home.join("auth");
    let mut keys = Vec::new();
    for entry in std::fs::read_dir(&store)
        .with_context(|| format!("list the credential store {}", store.display()))?
    {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)
            .with_context(|| format!("parse store entry {}", path.display()))?;
        if v.pointer("/addr").and_then(serde_json::Value::as_str) != Some(addr) {
            continue;
        }
        keys.extend(
            path.file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string),
        );
    }
    keys.sort();
    Ok(keys)
}

/// The resolution key `addr`'s first source is filed under when the
/// credentials acquired before it have the keys `parents`: the engine's
/// source config key (the serialized declaration, then its `env` when it has
/// one) through the store's `resolution_key`.
async fn first_source_key(
    ws: &Workspace,
    addr: &str,
    parents: &[String],
) -> anyhow::Result<String> {
    let spec = ws.get_spec(addr).await?;
    let def = hbuiltins::plugincredential::parse_declaration(&spec)?;
    let source = def.sources.first().context("a declaration with a source")?;
    let mut config = serde_json::to_string(source)?;
    let env = source.own_env(ws.dir.path())?;
    if !env.is_empty() {
        config.push('\n');
        config.push_str(&serde_json::to_string(&env)?);
    }
    Ok(heph::engine::credential_store::resolution_key(
        addr, &config, parents,
    ))
}

/// A credential that a source names is fetched once, under the chain of its first
/// fetch, and presenting it to the source's command reuses that fetch. A second
/// fetch, under the chain that already holds its own key, would run its command
/// again and file a second entry that nothing reads.
#[tokio::test]
async fn a_source_credential_is_fetched_once_under_its_first_fetch_key() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let counter = ws.dir.path().join("b-runs");
    ws.write_build_file(
        "auth",
        &format!(
            r#"{b}
target(name = "a", driver = "auth.credential",
       sources = [heph.auth.exec(
           ["sh", "-c", "printf '{{\"token\":\"a-with-%s\"}}' \"$B\""],
           fields = {{"token": "token"}},
           credentials = ["//auth:b"])],
       present = {{"env": {{"A": "${{token}}"}}}})
"#,
            b = counting_credential("b", &counter, "b1", "B"),
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "x", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:a"], run = ["printf '%s' \"$A\" > o.txt"])"#,
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:x").await?),
        "a-with-b1"
    );
    assert_eq!(
        std::fs::read_to_string(&counter)?.lines().count(),
        1,
        "b's command runs once"
    );
    assert_eq!(
        store_keys_of(&ws, "//auth:b")?,
        vec![first_source_key(&ws, "//auth:b", &[]).await?],
        "b has one entry, under the root chain it was first fetched with"
    );
    Ok(())
}

/// With two credentials on a source, the second is fetched under the first's key,
/// and each is fetched once. The presentation looks each one up under the chain
/// that it was acquired with, not under the chain that holds every key.
#[tokio::test]
async fn each_source_credential_is_fetched_once_under_the_keys_before_it() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let (c0, c1) = (ws.dir.path().join("b0-runs"), ws.dir.path().join("b-runs"));
    ws.write_build_file(
        "auth",
        &format!(
            r#"{b0}{b}
target(name = "a", driver = "auth.credential",
       sources = [heph.auth.exec(
           ["sh", "-c", "printf '{{\"token\":\"a-with-%s-%s\"}}' \"$B0\" \"$B\""],
           fields = {{"token": "token"}},
           credentials = ["//auth:b0", "//auth:b"])],
       present = {{"env": {{"A": "${{token}}"}}}})
"#,
            b0 = counting_credential("b0", &c0, "zero", "B0"),
            b = counting_credential("b", &c1, "one", "B"),
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "x", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:a"], run = ["printf '%s' \"$A\" > o.txt"])"#,
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:x").await?),
        "a-with-zero-one"
    );
    for (counter, name) in [(&c0, "b0"), (&c1, "b")] {
        assert_eq!(
            std::fs::read_to_string(counter)?.lines().count(),
            1,
            "{name}'s command runs once"
        );
    }
    let k0 = first_source_key(&ws, "//auth:b0", &[]).await?;
    assert_eq!(store_keys_of(&ws, "//auth:b0")?, vec![k0.clone()]);
    assert_eq!(
        store_keys_of(&ws, "//auth:b")?,
        vec![first_source_key(&ws, "//auth:b", &[k0]).await?],
        "b is keyed under b0's key, the chain its first fetch had"
    );
    Ok(())
}

/// Every store entry, as `(addr, key)`, sorted.
fn store_entries(ws: &Workspace) -> anyhow::Result<Vec<(String, String)>> {
    let store = ws.engine.home.join("auth");
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&store)
        .with_context(|| format!("list the credential store {}", store.display()))?
    {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)
            .with_context(|| format!("parse store entry {}", path.display()))?;
        let addr = v
            .pointer("/addr")
            .and_then(serde_json::Value::as_str)
            .with_context(|| format!("store entry {} names no addr", path.display()))?;
        let key = path
            .file_stem()
            .and_then(|s| s.to_str())
            .context("a store entry named by its key")?;
        entries.push((addr.to_string(), key.to_string()));
    }
    entries.sort();
    Ok(entries)
}

/// Every store entry is written under a key that a later run reads. If a source's
/// credential were fetched again under another chain (one that already holds its
/// own key), that would file an entry no later run asks for, which holds live
/// material until it lapses.
///
/// The test reaches a credential in each possible way: named by a consumer, by a
/// source's `credentials` (two of them, the second keyed under the first), and
/// through a delegation. One run files one entry for each credential. Then the
/// test removes one entry at a time and repeats the run from the disk tier. Only
/// that credential's source runs again, it files the entry under the same key, and
/// nothing else is written.
#[tokio::test]
async fn every_store_entry_is_one_a_later_run_reads() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let dir = ws.dir.path();
    let counters = [
        ("//auth:b0", dir.join("b0-runs")),
        ("//auth:b", dir.join("b-runs")),
        ("//auth:a", dir.join("a-runs")),
    ];
    let [(_, c0), (_, c1), (_, ca)] = &counters;
    ws.write_build_file(
        "auth",
        &format!(
            r#"{b0}{b}
target(name = "a", driver = "auth.credential",
       sources = [heph.auth.exec(
           ["sh", "-c", "echo x >> {ca}; printf '{{\"token\":\"a-with-%s-%s\"}}' \"$B0\" \"$B\""],
           fields = {{"token": "token"}},
           credentials = ["//auth:b0", "//auth:b"])],
       ttl = "10m",
       present = {{"env": {{"A": "${{token}}"}}}})
target(name = "d", driver = "auth.credential", sources = ["//auth:a"],
       present = {{"env": {{"D": "${{token}}"}}}})
"#,
            b0 = counting_credential("b0", c0, "zero", "B0"),
            b = counting_credential("b", c1, "one", "B"),
            ca = ca.display(),
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "x", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:a", "//auth:d"],
       run = ["printf '%s/%s' \"$A\" \"$D\" > o.txt"])"#,
    );
    let runs = || -> anyhow::Result<Vec<usize>> {
        counters
            .iter()
            .map(|(_, c)| Ok(std::fs::read_to_string(c)?.lines().count()))
            .collect()
    };

    assert_eq!(
        common::artifact_string(&*ws.run("//app:x").await?),
        "a-with-zero-one/a-with-zero-one"
    );
    let entries = store_entries(&ws)?;
    let mut addrs: Vec<&str> = entries.iter().map(|(a, _)| a.as_str()).collect();
    addrs.sort_unstable();
    assert_eq!(
        addrs,
        ["//auth:a", "//auth:b", "//auth:b0", "//auth:d"],
        "one entry per credential, and no second one for a source's credential: {entries:?}"
    );
    assert_eq!(runs()?, [1, 1, 1], "each source runs once");

    for (i, (addr, key)) in entries.iter().enumerate() {
        std::fs::remove_file(ws.engine.home.join("auth").join(format!("{key}.json")))
            .with_context(|| format!("remove {addr}'s entry"))?;
        // What the next `heph` sees: nothing in the process tier.
        ws.engine.forget_credentials();
        let before = runs()?;
        ws.run("//app:x").await?;
        assert_eq!(
            store_entries(&ws)?,
            entries,
            "removing {addr}'s entry {key}: a later run asks for that key and files it again, \
             and writes nothing else"
        );
        let ran: Vec<usize> = runs()?
            .iter()
            .zip(&before)
            .map(|(after, before)| after - before)
            .collect();
        // A delegation (`d`) runs no source of its own: its entry is filed
        // from `a`'s, which is still on disk.
        let expected: Vec<usize> = counters
            .iter()
            .map(|(c, _)| usize::from(c == addr))
            .collect();
        assert_eq!(ran, expected, "round {i}: only {addr}'s source runs again");
    }
    Ok(())
}

/// One acquisition serves every **concurrent** consumer. If the consumers ran one
/// after another, the test would prove only that the second reads what the first
/// cached.
///
/// So the command waits on a gate until all five consumers, each in its own
/// request, wait on its flight. Each request walks once, the command runs once,
/// and no flight is left behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_acquisition_serves_every_concurrent_consumer() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    ws.write_build_file("auth", &exec_cred("t", &g.script(PRINT_TOKEN)));
    let consumers: String = (0..5)
        .map(|i| consumer(&format!("c{i}"), r#""//auth:t""#, ""))
        .collect();
    ws.write_build_file("app", &consumers);
    let t = addr("//auth:t");
    deadline(&ws, async {
        let runs: Vec<Run> = (0..5)
            .map(|i| spawn_result(&ws, &ws.engine.new_state(), &format!("//app:c{i}")))
            .collect();
        until(|| ws.engine.credential_waiters_for_test(&t) == 5).await;
        g.open()?;
        for r in runs {
            r.await??;
        }
        anyhow::ensure!(g.runs() == 1, "one command run, got {}", g.runs());
        let walks = ws.engine.credential_walks_for_test();
        anyhow::ensure!(walks == 5, "one walk per request, got {walks}");
        anyhow::ensure!(ws.engine.credential_flights_for_test() == 0);
        Ok(())
    })
    .await
}

/// Material that has lapsed is acquired again, not handed on.
///
/// This is why the process cache is not the engine's `Memoizer`, which computes a
/// cell once and keeps it. In a long build with a short-lived token, it would hand
/// expired material to a target that starts late.
#[tokio::test]
async fn lapsed_material_is_re_acquired_rather_than_handed_on() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let counter = ws.dir.path().join("refreshes");
    let expiry = ws.dir.path().join("expiry");
    ws.write_build_file("auth", &lapsing_once_credential(&counter, &expiry));
    ws.write_build_file(
        "app",
        r#"
target(name = "first", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])
target(name = "second", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])
"#,
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:first").await?),
        "v1"
    );
    assert_eq!(acquisitions(&counter), 1);
    wait_past_expiry(&expiry).await?;
    assert_eq!(
        common::artifact_string(&*ws.run("//app:second").await?),
        "v2",
        "a target starting after the material lapsed must not be handed it"
    );
    assert_eq!(acquisitions(&counter), 2);
    Ok(())
}

/// A credential whose first acquisition lapses a few seconds later and whose
/// later ones live ten minutes. Each acquisition appends a line to `counter`
/// and yields the token `v<n>`; the first writes its absolute expiry, in unix
/// seconds, to `expiry`.
///
/// `date` gives whole seconds, so an expiry three seconds ahead is a lifetime of
/// two to three seconds. With the margin of `usable_at` (`min(60s, lifetime/2)`),
/// the material stays usable for at least a second after it is acquired. It has
/// certainly lapsed once the wall clock reaches what `expiry` holds.
fn lapsing_once_credential(counter: &std::path::Path, expiry: &std::path::Path) -> String {
    format!(
        r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{c}'; n=$(($(wc -l < '{c}'))); if [ \"$n\" = 1 ]; then e=$(($(date +%s)+3)); echo $e > '{e}'; printf '{{\"token\":\"v%s\",\"expires\":\"%s\"}}' \"$n\" \"$e\"; else printf '{{\"token\":\"v%s\",\"expires\":600}}' \"$n\"; fi"],
           fields = {{"token": "token"}}, expires = "expires")],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
        c = counter.display(),
        e = expiry.display(),
    )
}

/// How many times the credential behind `counter` was acquired.
fn acquisitions(counter: &std::path::Path) -> usize {
    std::fs::read_to_string(counter)
        .unwrap_or_default()
        .lines()
        .count()
}

/// Wait until the wall clock is past the unix timestamp written to `expiry`,
/// so the material carrying it has lapsed.
async fn wait_past_expiry(expiry: &std::path::Path) -> anyhow::Result<()> {
    let written = std::fs::read_to_string(expiry)
        .with_context(|| format!("read the expiry the first acquisition wrote to {expiry:?}"))?;
    let at: u64 = written
        .trim()
        .parse()
        .with_context(|| format!("parse the expiry {written:?}"))?;
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(at);
    while std::time::SystemTime::now() <= at {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    Ok(())
}

/// A second `heph` process reuses the material of the first and does not acquire
/// it again. Without this, a user would sign in for every command.
#[tokio::test]
async fn a_second_process_reuses_the_disk_tier() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let counter = ws.dir.path().join("cross-process");
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> {c}; printf '{{\"token\":\"v\",\"expires_in\":3600}}'"],
           fields = {{"token": "token"}}, expires = "expires_in")],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            c = counter.display()
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
    ws.run("//app:a").await?;

    // A second engine over the same on-disk store is what the next `heph`
    // invocation sees. Its process tier starts empty, so a hit here can only
    // come from the disk.
    let engine = ws.reopen()?;
    let addr = heph::htaddr::parse_addr("//app:a")?;
    Arc::clone(&engine)
        .result_addr(
            engine.new_state(),
            &addr,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await?;
    let acquisitions = std::fs::read_to_string(&counter).unwrap_or_default();
    assert_eq!(
        acquisitions.lines().count(),
        1,
        "a second process must reuse the disk tier, got {acquisitions:?}"
    );
    Ok(())
}

/// Every file under the credential store whose bytes contain `needle`.
fn store_files_holding(ws: &Workspace, needle: &str) -> Vec<std::path::PathBuf> {
    walkdir(&ws.engine.home.join("auth"))
        .into_iter()
        .filter(|f| {
            std::fs::read(f)
                .is_ok_and(|body| body.windows(needle.len()).any(|w| w == needle.as_bytes()))
        })
        .collect()
}

/// `persist = False` keeps material only in the process that acquired it: nothing
/// of it reaches the disk tier, the process reuses it, and the next process
/// acquires it again. A default credential beside it is still written. This proves
/// that the store works, so the missing entry is not an accident.
#[tokio::test]
async fn a_persist_false_credential_stays_off_disk_and_each_process_acquires_it()
-> anyhow::Result<()> {
    let ws = Workspace::new();
    let (mem_runs, disk_runs) = (ws.dir.path().join("mem"), ws.dir.path().join("disk"));
    ws.write_build_file(
        "auth",
        &format!(
            r#"{disk}
target(name = "mem", driver = "auth.credential", persist = False,
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> {m}; printf '{{\"token\":\"memsecret\",\"expires_in\":3600}}'"],
           fields = {{"token": "token"}}, expires = "expires_in")],
       present = {{"env": {{"MEM": "${{token}}"}}}})
"#,
            disk = counting_credential("disk", &disk_runs, "disksecret", "DISK"),
            m = mem_runs.display(),
        ),
    );
    for _ in 0..2 {
        assert_eq!(
            field_of(&acquire_on(&ws.engine, "//auth:mem").await?, "token"),
            "memsecret"
        );
        acquire_on(&ws.engine, "//auth:disk").await?;
    }
    assert_eq!(
        [acquisitions(&mem_runs), acquisitions(&disk_runs)],
        [1, 1],
        "the process tier serves both"
    );
    assert_eq!(
        store_keys_of(&ws, "//auth:disk")?.len(),
        1,
        "the default persists"
    );
    assert!(store_keys_of(&ws, "//auth:mem")?.is_empty());
    assert!(store_files_holding(&ws, "memsecret").is_empty());

    let next = ws.reopen()?;
    let got = acquire_on(&next, "//auth:mem").await?;
    assert!(!got.from_disk && got.memory_only);
    acquire_on(&next, "//auth:disk").await?;
    assert_eq!(
        [acquisitions(&mem_runs), acquisitions(&disk_runs)],
        [2, 1],
        "the next process acquires the memory-only credential again, and reads the other \
         from disk"
    );
    assert!(store_files_holding(&ws, "memsecret").is_empty());
    Ok(())
}

/// What is derived from a `persist = False` credential is not written either,
/// although each is persisted by default: a delegation to it, a producer whose
/// closure uses it, and a source that names it in `credentials`. The next process
/// acquires each again, from the root's next token.
#[tokio::test]
async fn what_is_derived_from_a_persist_false_credential_stays_off_disk() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let (root_runs, disk_runs) = (ws.dir.path().join("root"), ws.dir.path().join("disk"));
    ws.write_build_file(
        "auth",
        &format!(
            r#"{disk}
target(name = "root", driver = "auth.credential", persist = False,
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{r}'; printf '{{\"token\":\"rootsecret%s\"}}' \"$(($(wc -l < '{r}')))\""],
           fields = {{"token": "token"}})],
       ttl = "10m",
       present = {{"env": {{"ROOT": "${{token}}"}}}})
target(name = "alias", driver = "auth.credential", sources = ["//auth:root"],
       present = {{"env": {{"ALIAS": "${{token}}"}}}})
target(name = "mint", driver = "bash", cache = False, credentials = ["//auth:root"],
       out = {{"credential": "cred.json"}},
       run = ["printf '{{\"token\":\"kc-%s\",\"expires_in\":3600}}' \"$ROOT\" > cred.json"])
target(name = "kc", driver = "auth.credential", sources = ["//auth:mint"],
       present = {{"env": {{"KC": "${{token}}"}}}})
target(name = "child", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"child-%s\"}}' \"$ROOT\""],
           fields = {{"token": "token"}}, credentials = ["//auth:root"])],
       ttl = "10m",
       present = {{"env": {{"CHILD": "${{token}}"}}}})
"#,
            disk = counting_credential("disk", &disk_runs, "disksecret", "DISK"),
            r = root_runs.display(),
        ),
    );
    let derived = ["//auth:root", "//auth:alias", "//auth:kc", "//auth:child"];
    let tokens = async |engine: &Arc<heph::engine::Engine>| -> anyhow::Result<Vec<String>> {
        let mut out = Vec::new();
        for addr in derived {
            let got = acquire_on(engine, addr).await?;
            assert!(got.memory_only && !got.from_disk, "{addr}");
            out.push(field_of(&got, "token"));
        }
        Ok(out)
    };
    assert_eq!(
        tokens(&ws.engine).await?,
        [
            "rootsecret1",
            "rootsecret1",
            "kc-rootsecret1",
            "child-rootsecret1"
        ]
    );
    acquire_on(&ws.engine, "//auth:disk").await?;
    assert_eq!(
        store_keys_of(&ws, "//auth:disk")?.len(),
        1,
        "the default persists"
    );
    for addr in derived {
        assert!(store_keys_of(&ws, addr)?.is_empty(), "{addr} is on disk");
    }
    assert!(store_files_holding(&ws, "rootsecret1").is_empty());

    let next = ws.reopen()?;
    assert_eq!(
        tokens(&next).await?,
        [
            "rootsecret2",
            "rootsecret2",
            "kc-rootsecret2",
            "child-rootsecret2"
        ],
        "each is acquired again from the root's next token"
    );
    assert!(store_files_holding(&ws, "rootsecret").is_empty());
    Ok(())
}

/// An entry written before the credential declared `persist = False` is not served
/// after. The option is not in the key, so heph must not read the store at all.
#[tokio::test]
async fn persist_false_ignores_an_entry_written_before_it() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let runs = ws.dir.path().join("runs");
    let build = |persist: &str| {
        format!(
            r#"target(name = "t", driver = "auth.credential", persist = {persist},
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> {c}; printf '{{\"token\":\"v\",\"expires_in\":3600}}'"],
           fields = {{"token": "token"}}, expires = "expires_in")],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            c = runs.display()
        )
    };
    ws.write_build_file("auth", &build("True"));
    acquire_on(&ws.engine, "//auth:t").await?;
    assert_eq!(store_keys_of(&ws, "//auth:t")?.len(), 1);

    ws.write_build_file("auth", &build("False"));
    let next = ws.reopen()?;
    assert!(!acquire_on(&next, "//auth:t").await?.from_disk);
    assert_eq!(acquisitions(&runs), 2, "the old entry is not served");
    Ok(())
}

/// A producer credential `kc` (its source a `cache = False` target) whose
/// `persist` is `persist`, and `child`, persisted by default, whose source
/// names it. Each run of the producer mints `kc-<n>`, `n` counting its runs
/// in `runs`.
fn producer_persist_build(persist: &str, runs: &std::path::Path) -> String {
    format!(
        r#"target(name = "mint", driver = "bash", cache = False,
       out = {{"credential": "cred.json"}},
       run = ["echo x >> '{r}'; printf '{{\"token\":\"kc-%s\",\"expires_in\":3600}}' \"$(($(wc -l < '{r}')))\" > cred.json"])
target(name = "kc", driver = "auth.credential", sources = ["//auth:mint"], persist = {persist},
       present = {{"env": {{"KC": "${{token}}"}}}})
target(name = "child", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"child-%s\"}}' \"$KC\""],
           fields = {{"token": "token"}}, credentials = ["//auth:kc"])],
       ttl = "10m",
       present = {{"env": {{"CHILD": "${{token}}"}}}})
"#,
        r = runs.display()
    )
}

/// The same holds when the source is a producer target and not a command: an entry
/// written before the credential declared `persist = False` is not served after.
/// The producer runs again, and the material is kept in memory only.
#[tokio::test]
async fn persist_false_on_a_producer_ignores_an_entry_written_before_it() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let runs = ws.dir.path().join("runs");
    ws.write_build_file("auth", &producer_persist_build("True", &runs));
    assert_eq!(
        field_of(&acquire_on(&ws.engine, "//auth:kc").await?, "token"),
        "kc-1"
    );
    assert_eq!(store_keys_of(&ws, "//auth:kc")?.len(), 1);

    ws.write_build_file("auth", &producer_persist_build("False", &runs));
    let next = ws.reopen()?;
    let got = acquire_on(&next, "//auth:kc").await?;
    assert!(!got.from_disk, "the old entry is not served");
    assert!(got.memory_only);
    assert_eq!(field_of(&got, "token"), "kc-2", "the producer runs again");
    assert_eq!(acquisitions(&runs), 2);
    Ok(())
}

/// A credential derived from a `persist = False` producer credential is not
/// written, even when the store still holds an entry the producer wrote
/// before it declared `persist = False`.
#[tokio::test]
async fn what_is_derived_from_a_persist_false_producer_stays_off_disk() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let runs = ws.dir.path().join("runs");
    ws.write_build_file("auth", &producer_persist_build("True", &runs));
    acquire_on(&ws.engine, "//auth:kc").await?;
    assert_eq!(store_keys_of(&ws, "//auth:kc")?.len(), 1);

    ws.write_build_file("auth", &producer_persist_build("False", &runs));
    let next = ws.reopen()?;
    let got = acquire_on(&next, "//auth:child").await?;
    assert!(
        store_keys_of(&ws, "//auth:child")?.is_empty(),
        "//auth:child is on disk"
    );
    assert!(store_files_holding(&ws, "child-kc").is_empty());
    assert!(got.memory_only, "derived from memory-only material");
    assert_eq!(field_of(&got, "token"), "child-kc-2");
    Ok(())
}

/// Forgetting a credential (`heph auth logout <addr>`, `login --force`) also drops
/// what was derived from it, in both tiers. Three derived credentials are acquired
/// again on their next use, from the new `gcp` token:
///
/// - a kubeconfig that a producer target minted with `gcp`'s token;
/// - a credential whose source consumed that kubeconfig;
/// - a delegation to a delegation to `gcp`.
///
/// A credential that is not derived from the forgotten one is kept.
#[tokio::test]
async fn forgetting_a_credential_drops_what_was_derived_under_it() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let runs = |name: &str| ws.dir.path().join(format!("{name}-runs"));
    let (gcp_runs, deep_runs, other_runs) = (runs("gcp"), runs("deep"), runs("other"));
    ws.write_build_file(
        "auth",
        &format!(
            r#"{other}
target(name = "gcp", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{g}'; printf '{{\"token\":\"g%s\"}}' \"$(($(wc -l < '{g}')))\""],
           fields = {{"token": "token"}})],
       ttl = "10m",
       present = {{"env": {{"GCP": "${{token}}"}}}})
target(name = "kubeconfig-fetch", driver = "bash", cache = False, credentials = ["//auth:gcp"],
       out = {{"credential": "cred.json"}},
       run = ["printf '{{\"token\":\"kc-%s\",\"expires_in\":3600}}' \"$GCP\" > cred.json"])
target(name = "kubeconfig", driver = "auth.credential", sources = ["//auth:kubeconfig-fetch"],
       present = {{"env": {{"KC": "${{token}}"}}}})
target(name = "deep", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{d}'; printf '{{\"token\":\"deep-%s\"}}' \"$KC\""],
           fields = {{"token": "token"}}, credentials = ["//auth:kubeconfig"])],
       ttl = "10m",
       present = {{"env": {{"DEEP": "${{token}}"}}}})
target(name = "alias", driver = "auth.credential", sources = ["//auth:gcp"],
       present = {{"env": {{"ALIAS": "${{token}}"}}}})
target(name = "alias2", driver = "auth.credential", sources = ["//auth:alias"],
       present = {{"env": {{"ALIAS2": "${{token}}"}}}})
"#,
            other = counting_credential("other", &other_runs, "o", "OTHER"),
            g = gcp_runs.display(),
            d = deep_runs.display(),
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "x", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:deep", "//auth:other", "//auth:alias2"],
       run = ["printf '%s %s %s' \"$DEEP\" \"$OTHER\" \"$ALIAS2\" > o.txt"])"#,
    );
    let gcp = heph::htaddr::parse_addr("//auth:gcp")?;
    let counts = || [&gcp_runs, &deep_runs, &other_runs].map(|p| acquisitions(p.as_path()));

    assert_eq!(
        common::run_drain(&ws.engine, "//app:x").await,
        "deep-kc-g1 o g1"
    );
    assert_eq!(counts(), [1, 1, 1]);

    // The disk tier: a fresh process, whose process tier is empty, forgets
    // gcp. Every entry derived under it goes with it; `other`'s stays.
    let next = ws.reopen()?;
    next.forget_credential(&gcp)?;
    assert_eq!(
        common::run_drain(&next, "//app:x").await,
        "deep-kc-g2 o g2",
        "the kubeconfig, what consumed it, and a delegation to a delegation to gcp are \
         acquired again from the new gcp token"
    );
    assert_eq!(counts(), [2, 2, 1], "gcp, deep re-acquired; other served");

    // The process tier: this engine still holds g1's derivations in memory.
    ws.engine.forget_credential(&gcp)?;
    assert_eq!(
        common::run_drain(&ws.engine, "//app:x").await,
        "deep-kc-g3 o g3",
        "the cells derived under gcp are dropped with it"
    );
    assert_eq!(counts(), [3, 3, 1]);
    Ok(())
}

/// The key of a producer's credential covers what the producer reads, not only its
/// definition. An edit of the source file it reads (to name another cluster) does
/// not change its def hash. Still, the next `heph` must mint again, and not serve
/// the other cluster's credential until that expires.
#[tokio::test]
async fn editing_a_producers_source_file_mints_its_credential_again() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("auth/cluster.txt", "prod");
    ws.write_build_file(
        "auth",
        r#"
target(name = "mint", driver = "bash", cache = False, deps = [file("cluster.txt")],
       out = {"credential": "cred.json"},
       run = ["printf '{\"token\":\"kc-%s\",\"expires_in\":3600}' \"$(cat $SRC)\" > cred.json"])
target(name = "kc", driver = "auth.credential", sources = ["//auth:mint"],
       present = {"env": {"KC": "${token}"}})
"#,
    );
    assert_eq!(
        field_of(&acquire_on(&ws.engine, "//auth:kc").await?, "token"),
        "kc-prod"
    );
    // Served from the store while nothing changed.
    let next = ws.reopen()?;
    assert_eq!(
        field_of(&acquire_on(&next, "//auth:kc").await?, "token"),
        "kc-prod"
    );
    // Minted again once the file it reads changed.
    ws.write_file("auth/cluster.txt", "staging");
    let next = ws.reopen()?;
    assert_eq!(
        field_of(&acquire_on(&next, "//auth:kc").await?, "token"),
        "kc-staging",
        "the edited source file's credential, not the old cluster's"
    );
    Ok(())
}

/// The value of a `${read://}` reference in a producer is not in its def hash. It
/// reaches the credential's key through the producer's inputs, so when the value
/// changes, the next `heph` mints again.
#[tokio::test]
async fn a_read_value_change_mints_a_producers_credential_again() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let infra = |cluster: &str| {
        format!(
            r#"target(name = "cluster", driver = "bash", out = "c.txt",
       run = ["printf {cluster} > c.txt"])"#
        )
    };
    ws.write_build_file("infra", &infra("prod"));
    ws.write_build_file(
        "auth",
        r#"
target(name = "mint", driver = "bash", cache = False, out = {"credential": "cred.json"},
       run = ["printf '{\"token\":\"kc-%s\",\"expires_in\":3600}' '${read://infra:cluster}' > cred.json"])
target(name = "kc", driver = "auth.credential", sources = ["//auth:mint"],
       present = {"env": {"KC": "${token}"}})
"#,
    );
    assert_eq!(
        field_of(&acquire_on(&ws.engine, "//auth:kc").await?, "token"),
        "kc-prod"
    );
    ws.write_build_file("infra", &infra("staging"));
    let next = ws.reopen()?;
    assert_eq!(
        field_of(&acquire_on(&next, "//auth:kc").await?, "token"),
        "kc-staging",
        "the new value's credential, not the old one's"
    );
    Ok(())
}

/// The credentials that a producer's dependency closure uses include those of a
/// dep's dep and of a tool. Each is listed once, however many targets use it. They
/// are sorted by address, whatever the order the producer declares its deps in.
#[tokio::test]
async fn a_producers_closure_reaches_deps_of_deps_and_tools_once_each() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let cred = |name: &str| {
        format!(
            r#"target(name = "{name}", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_CLOSURE_{upper}"])],
       present = {{"env": {{"{upper}": "${{heph_e2e_closure_{name}}}"}}}})
"#,
            upper = name.to_ascii_uppercase(),
        )
    };
    let mut build: String = ["z", "y", "x", "w"].iter().map(|n| cred(n)).collect();
    build.push_str(
        r#"
target(name = "leaf", driver = "bash", cache = False, credentials = [":x"],
       out = "leaf.txt", run = ["true > leaf.txt"])
target(name = "mid", driver = "bash", cache = False, deps = [":leaf"],
       out = "mid.txt", run = ["true > mid.txt"])
target(name = "tool", driver = "bash", cache = False, credentials = [":y"],
       out = "tool.sh", run = ["true > tool.sh"])
target(name = "also_z", driver = "bash", cache = False, credentials = [":z"],
       out = "z.txt", run = ["true > z.txt"])
target(name = "deep", driver = "bash", cache = False, credentials = [":z"],
       deps = [":mid", ":also_z"], tools = [":tool"],
       out = "o.txt", run = ["true > o.txt"])
target(name = "ab", driver = "bash", cache = False, deps = [":also_z", ":mid"],
       out = "o.txt", run = ["true > o.txt"])
target(name = "ba", driver = "bash", cache = False, deps = [":mid", ":also_z"],
       out = "o.txt", run = ["true > o.txt"])
"#,
    );
    ws.write_build_file("auth", &build);
    let closure = |producer: &'static str| {
        let engine = Arc::clone(&ws.engine);
        async move {
            let found = engine
                .producer_closure_credentials(
                    &engine.new_state(),
                    &heph::htaddr::parse_addr(producer)?,
                )
                .await?;
            anyhow::Ok(found.iter().map(|a| a.format()).collect::<Vec<_>>())
        }
    };
    assert_eq!(
        closure("//auth:deep").await?,
        ["//auth:x", "//auth:y", "//auth:z"],
        "a dep's dep's (x), a tool's (y), and z once though two targets use it; \
         w, which nothing uses, not at all"
    );
    assert_eq!(closure("//auth:ab").await?, ["//auth:x", "//auth:z"]);
    assert_eq!(
        closure("//auth:ba").await?,
        closure("//auth:ab").await?,
        "independent of the order the deps are declared in"
    );
    Ok(())
}

/// When a producer has an uncached dep with inputs of its own, the credential's key
/// does not hold the output of that dep. The output need not be a function of the
/// dep's inputs, so with it in the key every process would mint again. The key
/// holds the dep's definition and inputs instead: a second process is served from
/// the store, and an edit of what the dep reads mints again.
#[tokio::test]
async fn an_uncached_dep_keys_its_producer_on_its_inputs_not_its_output() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let nonce_runs = ws.dir.path().join("nonce-runs");
    ws.write_file("auth/seed.txt", "s1");
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "nonce", driver = "bash", cache = False, deps = [file("seed.txt")],
       out = "n.txt",
       run = ["echo x >> '{n}'; printf '%s-%s' \"$(cat $SRC)\" \"$(($(wc -l < '{n}')))\" > n.txt"])
target(name = "mint", driver = "bash", cache = False, deps = {{"nonce": [":nonce"]}},
       out = {{"credential": "cred.json"}},
       run = ["printf '{{\"token\":\"kc-%s\",\"expires_in\":3600}}' \"$(cat $SRC_NONCE)\" > cred.json"])
target(name = "kc", driver = "auth.credential", sources = ["//auth:mint"],
       present = {{"env": {{"KC": "${{token}}"}}}})
"#,
            n = nonce_runs.display(),
        ),
    );
    assert_eq!(
        field_of(&acquire_on(&ws.engine, "//auth:kc").await?, "token"),
        "kc-s1-1"
    );
    let next = ws.reopen()?;
    assert_eq!(
        field_of(&acquire_on(&next, "//auth:kc").await?, "token"),
        "kc-s1-1",
        "served from the store: the uncached dep was not run to key it"
    );
    assert_eq!(
        std::fs::read_to_string(&nonce_runs)?.lines().count(),
        1,
        "a store hit runs none of the producer's uncached deps"
    );
    ws.write_file("auth/seed.txt", "s2");
    let next = ws.reopen()?;
    assert_eq!(
        field_of(&acquire_on(&next, "//auth:kc").await?, "token"),
        "kc-s2-2",
        "what the uncached dep reads keys the producer's credential"
    );
    Ok(())
}

/// A producer can name no credential itself and still depend on an uncached target
/// that uses one and writes a token which the producer embeds. The producer's
/// credential is then derived from that credential, and forgetting that one mints
/// the producer's again.
#[tokio::test]
async fn a_producer_is_derived_from_the_credentials_its_deps_use() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let gcp_runs = ws.dir.path().join("gcp-runs");
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "gcp", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{g}'; printf '{{\"token\":\"g%s\"}}' \"$(($(wc -l < '{g}')))\""],
           fields = {{"token": "token"}})],
       ttl = "10m",
       present = {{"env": {{"GCP": "${{token}}"}}}})
target(name = "tok", driver = "bash", cache = False, credentials = ["//auth:gcp"],
       out = "tok.txt", run = ["printf '%s' \"$GCP\" > tok.txt"])
target(name = "mint", driver = "bash", cache = False, deps = {{"tok": ["//auth:tok"]}},
       out = {{"credential": "cred.json"}},
       run = ["printf '{{\"token\":\"kc-%s\",\"expires_in\":3600}}' \"$(cat $SRC_TOK)\" > cred.json"])
target(name = "kc", driver = "auth.credential", sources = ["//auth:mint"],
       present = {{"env": {{"KC": "${{token}}"}}}})
"#,
            g = gcp_runs.display(),
        ),
    );
    let first = acquire_on(&ws.engine, "//auth:kc").await?;
    assert_eq!(field_of(&first, "token"), "kc-g1");
    assert!(
        first.derived_from.iter().any(|a| a == "//auth:gcp"),
        "derived from what its dep used: {:?}",
        first.derived_from
    );

    let next = ws.reopen()?;
    next.forget_credential(&heph::htaddr::parse_addr("//auth:gcp")?)?;
    assert_eq!(
        field_of(&acquire_on(&next, "//auth:kc").await?, "token"),
        "kc-g2",
        "forgetting what the dep used mints the producer's credential again"
    );
    Ok(())
}

/// A producer's credential is derived from what the producer's run held, not from
/// what a cell holds once the run ends.
///
/// - `j` is forgotten while the producer's dep runs. The producer's run then holds
///   a `j` acquired from its other source: another key, derived from `g2` and not
///   from `g`.
/// - `j` is forgotten again while the producer runs, so no cell holds it when the
///   run ends.
///
/// The credential is still derived from `g2`, so forgetting `g2` mints it again. It
/// is not written to disk under the key computed from the first `j`, because a
/// later run that holds the first `j` would be served it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_producer_is_derived_from_what_its_run_held() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let gates = tempfile::tempdir()?;
    let gate = |name: &str| gates.path().join(name);
    let (dep_started, dep_go) = (gate("dep-started"), gate("dep-go"));
    let (mint_started, mint_go) = (gate("mint-started"), gate("mint-go"));
    let mint_runs = gate("mint-runs");
    let token = |name: &str, var: &str| {
        format!(
            r#"target(name = "{name}", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"{name}\"}}'"],
           fields = {{"token": "token"}})],
       ttl = "10m", present = {{"env": {{"{var}": "${{token}}"}}}})
"#
        )
    };
    ws.write_build_file(
        "auth",
        &format!(
            r#"{g}{g2}
target(name = "j", driver = "auth.credential",
       sources = [
           heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"j-%s\"}}' \"$G\""],
               fields = {{"token": "token"}}, credentials = ["//auth:g"],
               when = "env:HEPH_E2E_F4_FIRST_SOURCE"),
           heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"j-%s\"}}' \"$G2\""],
               fields = {{"token": "token"}}, credentials = ["//auth:g2"]),
       ],
       ttl = "10m", present = {{"env": {{"J": "${{token}}"}}}})
target(name = "dep", driver = "bash", cache = False, out = "d.txt",
       run = ["touch '{dep_started}'; while [ ! -e '{dep_go}' ]; do sleep 0.02; done; printf d > d.txt"])
target(name = "mint", driver = "bash", cache = False, credentials = ["//auth:j"],
       deps = {{"d": ["//auth:dep"]}}, out = {{"credential": "cred.json"}},
       run = ["echo x >> '{mint_runs}'; touch '{mint_started}'; while [ ! -e '{mint_go}' ]; do sleep 0.02; done; printf '{{\"token\":\"kc-%s\",\"expires_in\":3600}}' \"$J\" > cred.json"])
target(name = "kc", driver = "auth.credential", sources = ["//auth:mint"],
       present = {{"env": {{"KC": "${{token}}"}}}})
"#,
            g = token("g", "G"),
            g2 = token("g2", "G2"),
            dep_started = dep_started.display(),
            dep_go = dep_go.display(),
            mint_runs = mint_runs.display(),
            mint_started = mint_started.display(),
            mint_go = mint_go.display(),
        ),
    );
    let j = heph::htaddr::parse_addr("//auth:j")?;
    let first_source = EnvVar::set("HEPH_E2E_F4_FIRST_SOURCE", "1");
    let acquiring = tokio::spawn({
        let engine = Arc::clone(&ws.engine);
        async move { acquire_on(&engine, "//auth:kc").await }
    });
    let scenario = async {
        // `kc`'s key is computed from `j` = j-g; its producer's dep runs.
        wait_for(&dep_started).await?;
        ws.engine.forget_credential(&j)?;
        drop(first_source);
        // Another request acquires `j` again: j-g2, under another key, in
        // the cell the producer's run reads. `kc`'s own request would run
        // again the resolution that its walk chose, under the same key.
        assert_eq!(
            field_of(&acquire_on(&ws.engine, "//auth:j").await?, "token"),
            "j-g2"
        );
        std::fs::write(&dep_go, "")?;
        // The producer's run holds that `j`.
        wait_for(&mint_started).await?;
        ws.engine.forget_credential(&j)?;
        std::fs::write(&mint_go, "")?;
        anyhow::Ok(acquiring.await??)
    };
    let got = tokio::time::timeout(std::time::Duration::from_secs(120), scenario)
        .await
        .context("the producer's acquisition hung")??;
    assert_eq!(field_of(&got, "token"), "kc-j-g2");
    assert!(
        got.derived_from.iter().any(|a| a == "//auth:g2"),
        "derived from what the run held: {:?}",
        got.derived_from
    );
    assert_eq!(
        store_keys_of(&ws, "//auth:kc")?,
        Vec::<String>::new(),
        "minted under another `j` than its key names: not written to disk"
    );

    ws.engine
        .forget_credential(&heph::htaddr::parse_addr("//auth:g2")?)?;
    assert_eq!(
        field_of(&acquire_on(&ws.engine, "//auth:kc").await?, "token"),
        "kc-j-g2"
    );
    assert_eq!(
        acquisitions(&mint_runs),
        2,
        "forgetting what the run's `j` was derived from mints `kc` again"
    );
    Ok(())
}

/// Here a dep of the producer, not the producer, holds the other identity.
///
/// `kc`'s key is computed from `j` = j-g. Then `j` is forgotten, and another
/// request acquires it again before the dep runs. So the dep runs with j-g2, under
/// another key, and the producer embeds what the dep wrote.
///
/// The producer's own run held nothing, but `j`'s cell holds another key than the
/// one in `kc`'s key. So `kc` is not written to disk, where a later run that holds
/// j-g would be served it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dep_holding_another_identity_keeps_the_producers_credential_off_disk()
-> anyhow::Result<()> {
    let ws = Workspace::new();
    let gates = tempfile::tempdir()?;
    let (pre_started, pre_go) = (
        gates.path().join("pre-started"),
        gates.path().join("pre-go"),
    );
    let token = |name: &str, var: &str| {
        format!(
            r#"target(name = "{name}", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"{name}\"}}'"],
           fields = {{"token": "token"}})],
       ttl = "10m", present = {{"env": {{"{var}": "${{token}}"}}}})
"#
        )
    };
    ws.write_build_file(
        "auth",
        &format!(
            r#"{g}{g2}
target(name = "j", driver = "auth.credential",
       sources = [
           heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"j-%s\"}}' \"$G\""],
               fields = {{"token": "token"}}, credentials = ["//auth:g"],
               when = "env:HEPH_E2E_DEP_FIRST_SOURCE"),
           heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"j-%s\"}}' \"$G2\""],
               fields = {{"token": "token"}}, credentials = ["//auth:g2"]),
       ],
       ttl = "10m", present = {{"env": {{"J": "${{token}}"}}}})
target(name = "pre", driver = "bash", cache = False, out = "p.txt",
       run = ["touch '{pre_started}'; while [ ! -e '{pre_go}' ]; do sleep 0.02; done; printf p > p.txt"])
target(name = "dep", driver = "bash", cache = False, credentials = ["//auth:j"],
       deps = {{"p": ["//auth:pre"]}}, out = "tok.txt",
       run = ["printf '%s' \"$J\" > tok.txt"])
target(name = "mint", driver = "bash", cache = False, deps = {{"tok": ["//auth:dep"]}},
       out = {{"credential": "cred.json"}},
       run = ["printf '{{\"token\":\"kc-%s\",\"expires_in\":3600}}' \"$(cat $SRC_TOK)\" > cred.json"])
target(name = "kc", driver = "auth.credential", sources = ["//auth:mint"],
       present = {{"env": {{"KC": "${{token}}"}}}})
"#,
            g = token("g", "G"),
            g2 = token("g2", "G2"),
            pre_started = pre_started.display(),
            pre_go = pre_go.display(),
        ),
    );
    let j = heph::htaddr::parse_addr("//auth:j")?;
    let first_source = EnvVar::set("HEPH_E2E_DEP_FIRST_SOURCE", "1");
    let acquiring = tokio::spawn({
        let engine = Arc::clone(&ws.engine);
        async move { acquire_on(&engine, "//auth:kc").await }
    });
    let scenario = async {
        // `kc`'s key is computed from `j` = j-g; the dep waits on `pre`.
        wait_for(&pre_started).await?;
        ws.engine.forget_credential(&j)?;
        drop(first_source);
        // Another request acquires `j` again, under its other source, in
        // the cell the dep's run reads.
        assert_eq!(
            field_of(&acquire_on(&ws.engine, "//auth:j").await?, "token"),
            "j-g2"
        );
        std::fs::write(&pre_go, "")?;
        anyhow::Ok(acquiring.await??)
    };
    let got = tokio::time::timeout(std::time::Duration::from_secs(120), scenario)
        .await
        .context("the producer's acquisition hung")??;
    assert_eq!(
        field_of(&got, "token"),
        "kc-j-g2",
        "the dep ran with the other `j`"
    );
    assert_eq!(
        store_keys_of(&ws, "//auth:kc")?,
        Vec::<String>::new(),
        "minted from another `j` than its key names: not written to disk"
    );
    Ok(())
}

/// The other output groups of a producer are material too, so without an expiry
/// they are not kept on disk either.
#[tokio::test]
async fn a_producers_files_are_not_left_at_rest_without_an_expiry() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "mint", driver = "bash", cache = False,
       out = {"kubeconfig": "kc.yaml"},
       run = ["printf 'token: unbounded-producer-secret' > kc.yaml"])
target(name = "t", driver = "auth.credential", sources = ["//auth:mint"],
       present = {"env": {"KUBECONFIG": "${file:kubeconfig}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["cat \"$KUBECONFIG\" > o.txt"])"#,
    );
    // The material still reaches the target.
    assert_eq!(
        common::artifact_string(&*ws.run("//app:a").await?),
        "token: unbounded-producer-secret"
    );
    // The only copy on disk is in the staging directory of the process, which
    // the next `heph` sweeps. The part of the store that lasts holds nothing.
    let auth = ws.engine.home.join("auth");
    let live = auth.join("files").join("live");
    let mut staged = 0usize;
    for f in walkdir(&auth) {
        let body = String::from_utf8_lossy(&std::fs::read(&f).unwrap_or_default()).into_owned();
        if !body.contains("unbounded-producer-secret") {
            continue;
        }
        assert!(
            f.starts_with(&live),
            "unbounded material must not be promoted out of staging: {}",
            f.display()
        );
        staged += 1;
    }
    assert_eq!(staged, 1, "the staged copy should exist exactly once");
    Ok(())
}

/// The files of the same producer with a `ttl` **are** kept: heph stores material
/// for later runs only when it has a lifetime.
#[tokio::test]
async fn a_producers_files_are_kept_once_a_ttl_gives_them_a_lifetime() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "mint", driver = "bash", cache = False,
       out = {"kubeconfig": "kc.yaml"},
       run = ["printf 'token: bounded-producer-secret' > kc.yaml"])
target(name = "t", driver = "auth.credential", sources = ["//auth:mint"],
       ttl = "6h",
       present = {"env": {"KUBECONFIG": "${file:kubeconfig}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["cat \"$KUBECONFIG\" > o.txt"])"#,
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:a").await?),
        "token: bounded-producer-secret"
    );
    let auth = ws.engine.home.join("auth");
    let live = auth.join("files").join("live");
    let durable = walkdir(&auth)
        .into_iter()
        .filter(|f| !f.starts_with(&live))
        .any(|f| {
            String::from_utf8_lossy(&std::fs::read(&f).unwrap_or_default())
                .contains("bounded-producer-secret")
        });
    assert!(durable, "material with a declared lifetime is kept");
    Ok(())
}

/// One acquisition serves every consumer in a run. An `exec` source that runs a
/// vendor CLI can take most of a second, and two hundred consumers must not pay
/// that two hundred times.
#[tokio::test]
async fn one_acquisition_serves_every_consumer() -> anyhow::Result<()> {
    let ws = Workspace::new();
    // The command appends to a counter file, so the number of acquisitions is
    // observable from outside.
    let counter = ws.dir.path().join("acquisitions");
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> {c}; printf '{{\"token\":\"once\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            c = counter.display()
        ),
    );
    let consumers: String = (0..5)
        .map(|i| {
            format!(
                r#"target(name = "a{i}", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])
"#
            )
        })
        .collect();
    ws.write_build_file("app", &consumers);

    for i in 0..5 {
        assert_eq!(
            common::artifact_string(&*ws.run(&format!("//app:a{i}")).await?),
            "once"
        );
    }
    let runs = std::fs::read_to_string(&counter).unwrap_or_default();
    assert_eq!(
        runs.lines().count(),
        1,
        "five consumers must cause one acquisition, got {runs:?}"
    );
    Ok(())
}

/// A cache hit acquires nothing, so a credential costs nothing in a fully cached
/// build.
#[tokio::test]
async fn a_cache_hit_acquires_nothing() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let counter = ws.dir.path().join("acquisitions");
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> {c}; printf '{{\"token\":\"v\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            c = counter.display()
        ),
    );
    // Cacheable, because the output does not depend on the identity.
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt",
       credentials = ["//auth:t"], run = ["printf 'constant' > o.txt"])"#,
    );

    ws.run("//app:a").await?;
    let after_first = std::fs::read_to_string(&counter).unwrap_or_default();
    assert_eq!(after_first.lines().count(), 1);

    // A second engine over the same on-disk cache: the next `heph` invocation.
    let engine = ws.reopen()?;
    let addr = heph::htaddr::parse_addr("//app:a")?;
    Arc::clone(&engine)
        .result_addr(
            engine.new_state(),
            &addr,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await?;
    let after_second = std::fs::read_to_string(&counter).unwrap_or_default();
    assert_eq!(
        after_second.lines().count(),
        1,
        "a cache hit must not acquire, got {after_second:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// A producer runs nested inside its consumer's run
// ---------------------------------------------------------------------------

/// The limit of a run that hangs when it fails: a nested producer that waits on a
/// pool its consumer holds waits forever. That must fail the test, not the CI
/// job.
const NESTED_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// A producer target behind a credential, and a sandboxed consumer of it.
fn write_nested_producer(ws: &htestkit::Workspace) {
    ws.write_build_file(
        "auth",
        r#"
target(name = "fetch", driver = "bash", cache = False,
       out = {"credential": "cred.json"},
       run = ["printf '{\"token\":\"nested\",\"expires_in\":600}' > cred.json"])
target(name = "t", driver = "auth.credential", sources = ["//auth:fetch"],
       present = {"env": {"T": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
}

/// A workspace whose engine has a `sandbox` pool of `slots` and 4 cpus, with
/// the buildfile provider and the managed bash driver.
fn sandbox_pool_ws(slots: usize) -> anyhow::Result<htestkit::Workspace> {
    pools_ws(&[(hplugin::provider::PoolName::SANDBOX, slots)])
}

/// A workspace whose engine bounds each named pool to its count of slots.
fn pools_ws(pools: &[(&str, usize)]) -> anyhow::Result<htestkit::Workspace> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().to_path_buf();
    let mut cfg = heph::engine::Config {
        parallelism: Some(4),
        ..heph::engine::Config::for_tests(root.clone())
    };
    for (pool, slots) in pools {
        cfg.resources.insert(
            hplugin::provider::PoolName::try_from((*pool).to_string())?,
            hcore::capacity::PoolSpec::from_written(pool, None, Some(&slots.to_string()))?,
        );
    }
    let mut engine = heph::engine::Engine::new(cfg)?;
    engine.register_provider(move |init| {
        Box::new(heph::pluginbuildfile::Provider::new(
            root,
            init.runtime.clone(),
            Arc::clone(&init.functions),
        ))
    })?;
    engine.register_managed_driver(|_| {
        Box::new(heph::pluginexec::Driver::new_bash().with_host_path())
    })?;
    let engine = Arc::new(engine);
    engine.install_exec_runner_host();
    Ok(htestkit::Workspace {
        dir: dir.into(),
        engine,
    })
}

/// How many runs are queued for admission (cpu or a `sandbox` slot) right
/// now; 0 before the pool is built.
fn queued(ws: &htestkit::Workspace) -> usize {
    ws.engine.resource_snapshot().map_or(0, |s| s.main.queued)
}

/// The consumer acquires its credential before it takes a `sandbox` slot, so
/// with a single slot the producer gets it, runs, and gives it back before
/// the consumer asks for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_credential_producer_runs_with_the_pool_exhausted() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(1)?;
    write_nested_producer(&ws);

    let res = tokio::time::timeout(NESTED_DEADLINE, ws.run("//app:a"))
        .await
        .with_context(|| format!("the consumer hung: {:?}", ws.engine.resource_snapshot()))??;
    assert_eq!(common::artifact_string(&res), "nested");
    Ok(())
}

/// The producer's own uncached dep needs a `sandbox` slot too. If the producer ran
/// inside its consumer's run, that dep would wait forever for the one slot, which
/// the consumer holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_credential_producer_with_an_uncached_dep_runs_with_one_sandbox_slot()
-> anyhow::Result<()> {
    let ws = sandbox_pool_ws(1)?;
    ws.write_build_file(
        "auth",
        r#"
target(name = "gen", driver = "bash", cache = False, out = "g.txt", run = ["printf x > g.txt"])
target(name = "fetch", driver = "bash", cache = False, deps = {"g": ["//auth:gen"]},
       out = {"credential": "cred.json"},
       run = ["printf '{\"token\":\"nested\",\"expires_in\":600}' > cred.json"])
target(name = "t", driver = "auth.credential", sources = ["//auth:fetch"],
       present = {"env": {"T": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );

    let res = tokio::time::timeout(NESTED_DEADLINE, ws.run("//app:a"))
        .await
        .with_context(|| format!("the consumer hung: {:?}", ws.engine.resource_snapshot()))??;
    assert_eq!(common::artifact_string(&res), "nested");
    Ok(())
}

/// A plain run of the producer beside a consumer of its credential, with one
/// `sandbox` slot. The plain run holds the producer's build lock while it waits
/// for the slot. If the consumer held that slot while it acquired its credential,
/// it would wait for the producer's build lock, and neither would move.
///
/// The test forces this order: the consumer's first credential is an `exec` source
/// that waits on a gate, and the plain run starts during that wait. The gate opens
/// only once the plain run is queued for admission (or done).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plain_run_of_the_producer_beside_its_consumer_runs_with_one_sandbox_slot()
-> anyhow::Result<()> {
    let ws = sandbox_pool_ws(1)?;
    let gates = tempfile::tempdir()?;
    let parked = gates.path().join("parked");
    let gate = gates.path().join("open");
    write_nested_producer(&ws);
    ws.write_build_file(
        "gate",
        &format!(
            r#"
target(name = "g", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "touch '{parked}'; while [ ! -e '{gate}' ]; do sleep 0.02; done; printf '{{\"token\":\"g\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"env": {{"G": "${{token}}"}}}})
"#,
            parked = parked.display(),
            gate = gate.display(),
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "b", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//gate:g", "//auth:t"], run = ["printf '%s%s' \"$G\" \"$T\" > o.txt"])"#,
    );

    // Each run is on a task of its own, so a run that blocks its task cannot
    // stall the code that opens the gate, or the deadline.
    let ws = Arc::new(ws);
    let consumer = tokio::spawn({
        let ws = Arc::clone(&ws);
        async move { ws.run("//app:b").await }
    });
    let scenario = async {
        let deadline = std::time::Instant::now() + NESTED_DEADLINE;
        while !parked.exists() {
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "the gate credential never ran"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let plain = tokio::spawn({
            let ws = Arc::clone(&ws);
            async move { ws.run("//auth:fetch").await }
        });
        while !plain.is_finished() && queued(&ws) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        std::fs::write(&gate, "")?;
        let plain = plain.await??;
        let consumer = consumer.await??;
        anyhow::Ok((consumer, plain))
    };
    let (consumer, plain) = tokio::time::timeout(NESTED_DEADLINE, scenario)
        .await
        .with_context(|| {
            format!(
                "the consumer and the plain run hung: {:?}",
                ws.engine.resource_snapshot()
            )
        })??;
    assert_eq!(common::artifact_string(&consumer), "gnested");
    assert!(
        common::artifact_string(&plain).contains("nested"),
        "the plain run built the producer"
    );
    Ok(())
}

/// A credential whose source is a target works at `-j 1`: the producer takes the
/// only cpu and gives it back before its consumer asks for it.
#[tokio::test]
async fn a_target_sourced_credential_runs_at_j1() -> anyhow::Result<()> {
    let ws = Workspace::with_parallelism(1);
    write_nested_producer(&ws);

    let res = tokio::time::timeout(NESTED_DEADLINE, ws.run("//app:a"))
        .await
        .context("the consumer hung: its producer is waiting for cpu admission")??;
    assert_eq!(common::artifact_string(&res), "nested");
    Ok(())
}

// ---------------------------------------------------------------------------
// Material that lapses while the run waits for admission
// ---------------------------------------------------------------------------

/// Material that lapses while its consumer is queued for the only `sandbox` slot is
/// acquired again once the run is admitted, not handed on.
///
/// `//app:hold` takes the slot and waits on a gate. The consumer acquires its
/// credential (the first acquisition, which lapses three seconds later) and queues
/// behind it. The gate opens only once the wall clock is past that expiry, so the
/// consumer is admitted with lapsed material. It refreshes the material without
/// giving back the slot, because an `exec` source runs again from its kept
/// resolution. Then it runs with `v2`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn material_that_lapses_while_queued_is_acquired_again() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(1)?;
    let gates = tempfile::tempdir()?;
    let started = gates.path().join("started");
    let gate = gates.path().join("open");
    let counter = gates.path().join("acquisitions");
    let expiry = gates.path().join("expiry");
    ws.write_build_file("auth", &lapsing_once_credential(&counter, &expiry));
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "hold", driver = "bash", out = "o.txt", cache = False,
       run = ["touch '{started}'; while [ ! -e '{gate}' ]; do sleep 0.02; done; printf held > o.txt"])
target(name = "c", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])
"#,
            started = started.display(),
            gate = gate.display(),
        ),
    );

    let ws = Arc::new(ws);
    let hold = tokio::spawn({
        let ws = Arc::clone(&ws);
        async move { ws.run("//app:hold").await }
    });
    let scenario = async {
        while !started.exists() {
            anyhow::ensure!(!hold.is_finished(), "the holder ended before it started");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let consumer = tokio::spawn({
            let ws = Arc::clone(&ws);
            async move { ws.run("//app:c").await }
        });
        // A queued consumer holds its credential and no pool.
        while queued(&ws) == 0 {
            anyhow::ensure!(
                !consumer.is_finished(),
                "the consumer ended without queueing behind the holder"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        anyhow::ensure!(
            acquisitions(&counter) == 1,
            "the consumer queued holding its first acquisition"
        );
        wait_past_expiry(&expiry).await?;
        std::fs::write(&gate, "")?;
        hold.await??;
        anyhow::Ok(consumer.await??)
    };
    let consumer = tokio::time::timeout(NESTED_DEADLINE, scenario)
        .await
        .with_context(|| format!("the consumer hung: {:?}", ws.engine.resource_snapshot()))??;
    assert_eq!(
        common::artifact_string(&consumer),
        "v2",
        "material that lapsed in the queue must not be handed to the run"
    );
    assert_eq!(
        acquisitions(&counter),
        2,
        "acquired once more, and only once"
    );
    Ok(())
}

/// The same, one level down: the material that lapses is a credential of a producer
/// target, which a credential source builds for its consumer. The producer queues
/// for the only `sandbox` slot behind `//app:hold`, and its material lapses there.
/// The material is acquired again from its source, which gives fresh material each
/// run, so the lapsed material is not handed over a second time. The producer runs
/// with `v2`, and so does its consumer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn material_of_a_producer_that_lapses_while_it_is_queued_is_acquired_again()
-> anyhow::Result<()> {
    let ws = sandbox_pool_ws(1)?;
    let gates = tempfile::tempdir()?;
    let started = gates.path().join("started");
    let gate = gates.path().join("open");
    let counter = gates.path().join("acquisitions");
    let expiry = gates.path().join("expiry");
    ws.write_build_file(
        "auth",
        &format!(
            r#"{lapsing}
target(name = "fetch", driver = "bash", cache = False, credentials = ["//auth:t"],
       out = {{"credential": "cred.json"}},
       run = ["printf '{{\"token\":\"%s\",\"expires_in\":600}}' \"$T\" > cred.json"])
target(name = "kube", driver = "auth.credential", sources = ["//auth:fetch"],
       present = {{"env": {{"K": "${{token}}"}}}})
"#,
            lapsing = lapsing_once_credential(&counter, &expiry),
        ),
    );
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "hold", driver = "bash", out = "o.txt", cache = False,
       run = ["touch '{started}'; while [ ! -e '{gate}' ]; do sleep 0.02; done; printf held > o.txt"])
target(name = "c", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:kube"], run = ["printf '%s' \"$K\" > o.txt"])
"#,
            started = started.display(),
            gate = gate.display(),
        ),
    );

    let ws = Arc::new(ws);
    let hold = tokio::spawn({
        let ws = Arc::clone(&ws);
        async move { ws.run("//app:hold").await }
    });
    let scenario = async {
        while !started.exists() {
            anyhow::ensure!(!hold.is_finished(), "the holder ended before it started");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let consumer = tokio::spawn({
            let ws = Arc::clone(&ws);
            async move { ws.run("//app:c").await }
        });
        // The queued run is the producer, behind the holder, and it has its
        // credential: the consumer queues for nothing before it has its own
        // material.
        while queued(&ws) == 0 {
            anyhow::ensure!(
                !consumer.is_finished(),
                "the consumer ended without its producer queueing behind the holder"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        anyhow::ensure!(
            acquisitions(&counter) == 1,
            "the producer queued holding its first acquisition"
        );
        wait_past_expiry(&expiry).await?;
        std::fs::write(&gate, "")?;
        hold.await??;
        anyhow::Ok(consumer.await?)
    };
    let consumer = tokio::time::timeout(NESTED_DEADLINE, scenario)
        .await
        .with_context(|| format!("the consumer hung: {:?}", ws.engine.resource_snapshot()))??
        .map_err(|e| anyhow::anyhow!("the consumer failed: {e:#}"))?;
    assert_eq!(
        common::artifact_string(&consumer),
        "v2",
        "material that lapsed in the producer's queue must not reach the producer's run"
    );
    assert_eq!(
        acquisitions(&counter),
        2,
        "acquired once more, and only once"
    );
    Ok(())
}

/// When the source of a producer's own credential returns lapsed material, the
/// consumer's acquisition fails and says so. The error names each address once:
/// the consumer's acquisition adds the line that names the producer, and nothing
/// under it names the producer again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_producer_handed_lapsed_material_fails_its_consumer_naming_each_address_once()
-> anyhow::Result<()> {
    let ws = sandbox_pool_ws(1)?;
    ws.write_build_file(
        "auth",
        r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"token\":\"stale\",\"expires\":\"1\"}'"],
           fields = {"token": "token"}, expires = "expires")],
       present = {"env": {"T": "${token}"}})
target(name = "fetch", driver = "bash", cache = False, credentials = ["//auth:t"],
       out = {"credential": "cred.json"},
       run = ["printf '{\"token\":\"%s\",\"expires_in\":600}' \"$T\" > cred.json"])
target(name = "kube", driver = "auth.credential", sources = ["//auth:fetch"],
       present = {"env": {"K": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "c", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:kube"], run = ["printf '%s' \"$K\" > o.txt"])"#,
    );

    let res = tokio::time::timeout(NESTED_DEADLINE, ws.run("//app:c"))
        .await
        .with_context(|| format!("the consumer hung: {:?}", ws.engine.resource_snapshot()))?;
    let err = expect_err(
        res,
        "a producer handed lapsed material must fail its consumer",
    );
    let msg = format!("{err:#}");
    assert!(
        msg.contains(
            "credential //auth:kube via target(//auth:fetch): credential //auth:t: source 1 \
             (exec(sh)) handed back material that had already expired"
        ),
        "{msg}"
    );
    assert_eq!(
        msg.matches("//auth:fetch").count(),
        1,
        "the producer is named once: {msg}"
    );
    Ok(())
}

/// The source of a producer's own credential returns expired material, as when a
/// kubeconfig target uses a gcloud login. When that source declares a sign-in, the
/// failure offers `heph auth login` for the lapsed credential, which renews its
/// session. When it declares none, the failure offers no command.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lapse_whose_source_signs_in_offers_heph_auth_login() -> anyhow::Result<()> {
    let command = "run `heph auth login //auth:t`";
    for (login, offered) in [(r#", login = ["true"]"#, true), ("", false)] {
        let ws = sandbox_pool_ws(1)?;
        ws.write_build_file(
            "auth",
            &format!(
                r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"stale\",\"expires\":\"1\"}}'"],
           fields = {{"token": "token"}}, expires = "expires"{login})],
       present = {{"env": {{"T": "${{token}}"}}}})
target(name = "fetch", driver = "bash", cache = False, credentials = ["//auth:t"],
       out = {{"credential": "cred.json"}},
       run = ["printf '{{\"token\":\"%s\",\"expires_in\":600}}' \"$T\" > cred.json"])
target(name = "kube", driver = "auth.credential", sources = ["//auth:fetch"],
       present = {{"env": {{"K": "${{token}}"}}}})
"#
            ),
        );
        ws.write_build_file(
            "app",
            r#"target(name = "c", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:kube"], run = ["printf '%s' \"$K\" > o.txt"])"#,
        );

        // The recorded failure, as a renderer reads it: `run` flattens it to
        // its message.
        let rs = ws.engine.new_state();
        let addr = heph::htaddr::parse_addr("//app:c")?;
        let run = tokio::time::timeout(
            NESTED_DEADLINE,
            ws.engine.clone().result_addr(
                rs.clone(),
                &addr,
                heph::engine::OutputMatcher::All,
                &heph::engine::ResultOptions::default(),
            ),
        )
        .await
        .with_context(|| format!("the consumer hung: {:?}", ws.engine.resource_snapshot()))?;
        assert!(
            run.is_err(),
            "a producer handed lapsed material must fail its consumer"
        );
        let failures = rs.take_failures();
        let hints: Vec<&str> = failures
            .iter()
            .flat_map(|f| f.record.diagnostic.hints.iter())
            .map(|h| h.text.as_str())
            .collect();
        assert_eq!(
            hints.contains(&command),
            offered,
            "login {login:?}: {hints:?}"
        );
        // When the command is offered, it comes first, and the advice after it
        // says why. When it is not, the hint is the whole advice of the lapse.
        let advice = hints.iter().position(|h| {
            h.contains(if offered {
                "that renews the source's session"
            } else {
                "renew the source's own session"
            })
        });
        assert!(advice.is_some(), "the lapse's own advice: {hints:?}");
        if offered {
            assert!(
                hints.iter().position(|h| *h == command) < advice,
                "the command first: {hints:?}"
            );
        }
    }
    Ok(())
}

/// When a source returns material that has already lapsed, the run fails after one
/// acquisition, because another one would return the same. The error is typed and
/// names the credential and the source. The run gives back every pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn material_lapsed_when_acquired_fails_the_run_at_once() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(1)?;
    let counter = ws.dir.path().join("acquisitions");
    // `"1"` is a unix timestamp in 1970, so the material is always lapsed.
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{c}'; printf '{{\"token\":\"stale\",\"expires\":\"1\"}}'"],
           fields = {{"token": "token"}}, expires = "expires")],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            c = counter.display()
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "c", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );

    let res = tokio::time::timeout(NESTED_DEADLINE, ws.run("//app:c"))
        .await
        .with_context(|| format!("the consumer hung: {:?}", ws.engine.resource_snapshot()))?;
    let err = expect_err(res, "material that is always lapsed must fail the run");
    // The unit tests of `credential_lapse.rs` check the cause's type and hint.
    let msg = format!("{err:#}");
    assert!(
        msg.contains(
            "credential //auth:t: source 1 (exec(sh)) handed back material that had already \
             expired"
        ),
        "must name the credential and its source: {msg}"
    );
    assert_eq!(acquisitions(&counter), 1, "acquiring again would not help");

    let snap = ws
        .engine
        .resource_snapshot()
        .context("the run was admitted, so the pool is built")?;
    let held = |name: &str| {
        snap.main
            .pools
            .iter()
            .find(|p| p.pool.as_str() == name)
            .map_or(0, |p| p.held)
    };
    assert_eq!(
        (
            held(hplugin::provider::PoolName::SANDBOX),
            held(hplugin::provider::PoolName::CPU),
            snap.main.queued
        ),
        (0, 0, 0),
        "every round gave back what it was admitted to: {snap:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// What a credential's walk resolves, and what it holds while it does
// ---------------------------------------------------------------------------

/// A wrap runner whose `runner.json` the target writes itself. With
/// `cache = False` every new request builds it again, and so has to queue for it.
fn wrap_runner(name: &str, extra: &str) -> String {
    format!(
        r#"
target(name = "{name}", driver = "bash", out = "runner.json", cache = False, {extra}
       run = """cat > $OUT <<'JSON'
{{"version": 1, "fingerprint": "fp-{name}", "runner": "wrap", "config": {{"prefix": ["/usr/bin/env"]}}}}
JSON""")
"#
    )
}

/// What the other request's walk of the credential has to build, and so queues for
/// behind the holder. See [`refresh_while_another_walk_waits_for_admission`].
#[derive(Clone, Copy)]
enum T1Blocker {
    /// The probe of the first source builds the runner it probes under. The
    /// source is then skipped.
    Runner,
    /// The first source runs from a tool that does not resolve until the other
    /// request walks. So that walk picks the first source, and then builds its
    /// kept tool sandbox.
    ToolSandbox,
}

/// The CLI `//tools:cli` builds in the [`T1Blocker::ToolSandbox`] rows.
const T1_TOOL_CLI: &str = "heph-t1-tool-cli";

/// A running target refreshes its credential while another request's first fetch of
/// that credential waits for the slot the target holds. The fetch needs the slot
/// to build either the runner its first source probes under, or the kept sandbox
/// for the tools of the source it picked.
///
/// The refresh must not wait on that first fetch. It returns fresh material, the
/// holder then ends, and the other request's build gets the slot.
async fn refresh_while_another_walk_waits_for_admission(
    ws: &htestkit::Workspace,
    blocker: T1Blocker,
) -> anyhow::Result<()> {
    use heph::engine::credential::Chain;
    use heph::engine::{OutputMatcher, ResultOptions};

    let gates = tempfile::tempdir()?;
    let parked = gates.path().join("parked");
    let gate = gates.path().join("open");
    let counter = gates.path().join("acquisitions");
    let expiry = gates.path().join("expiry");
    let s0 = match blocker {
        // The first source probes under `//r:r` for a program that does not
        // exist, so it is skipped, but only once the runner is built.
        T1Blocker::Runner => {
            ws.write_build_file("r", &wrap_runner("r", ""));
            r#"heph.auth.exec(["heph-t1-absent-program"], runner = "//r:r",
                          fields = {"token": "token"})"#
                .to_owned()
        }
        // The package of the first source's tool fails to evaluate, so the
        // holder's walk skips that source. The test fixes the package before
        // the other request walks. That request sees the fix, because the
        // engine keeps an evaluated package for its whole life, but evaluates
        // a failed one again on the next request.
        T1Blocker::ToolSandbox => {
            ws.write_build_file("tools", r#"fail("the tool is not there yet")"#);
            format!(
                r#"heph.auth.exec(["{T1_TOOL_CLI}"], tools = ["//tools:cli"],
                          fields = {{"token": "token"}})"#
            )
        }
    };
    // The second source's material lives four seconds the first time, and ten
    // minutes after that.
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "c", driver = "auth.credential",
       sources = [
           {s0},
           heph.auth.exec(["sh", "-c",
               "echo x >> '{c}'; n=$(($(wc -l < '{c}'))); if [ \"$n\" = 1 ]; then e=$(($(date +%s)+4)); echo $e > '{e}'; printf '{{\"token\":\"v%s\",\"expires\":\"%s\"}}' \"$n\" \"$e\"; else printf '{{\"token\":\"v%s\",\"expires\":600}}' \"$n\"; fi"],
               fields = {{"token": "token"}}, expires = "expires"),
       ],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            c = counter.display(),
            e = expiry.display(),
        ),
    );
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "hold", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:c"],
       run = ["touch '{parked}'; while [ ! -e '{gate}' ]; do sleep 0.02; done; printf '%s' \"$T\" > o.txt"])
"#,
            parked = parked.display(),
            gate = gate.display(),
        ),
    );
    let cred = heph::htaddr::parse_addr("//auth:c")?;
    let hold = heph::htaddr::parse_addr("//app:hold")?;

    // The holder runs on a request that the test keeps, so that the test can
    // refresh on the same request.
    let rs1 = ws.engine.new_state();
    let holder = tokio::spawn({
        let (engine, rs1, hold) = (Arc::clone(&ws.engine), Arc::clone(&rs1), hold.clone());
        async move {
            engine
                .result_addr(rs1, &hold, OutputMatcher::All, &ResultOptions::default())
                .await
        }
    });
    let scenario = async {
        while !parked.exists() {
            anyhow::ensure!(!holder.is_finished(), "the holder ended before it parked");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        anyhow::ensure!(acquisitions(&counter) == 1, "the holder acquired once");
        wait_past_expiry(&expiry).await?;
        if let T1Blocker::ToolSandbox = blocker {
            let script = gates.path().join("cli.sh");
            std::fs::write(&script, "#!/bin/sh\nprintf '{\"token\":\"tool\"}'\n")?;
            ws.write_build_file(
                "tools",
                &format!(
                    r#"target(name = "cli", driver = "bash", out = "{T1_TOOL_CLI}",
       run = "cp '{script}' $OUT && chmod +x $OUT")
"#,
                    script = script.display()
                ),
            );
        }

        // The other request makes a first fetch. It has to build the runner, or
        // the tool sandbox of the source it picked, so it queues behind the
        // holder.
        let walk = tokio::spawn({
            let (engine, cred) = (Arc::clone(&ws.engine), cred.clone());
            async move {
                engine
                    .acquire_credential(&engine.new_state(), &cred, &Chain::root())
                    .await
            }
        });
        while queued(ws) == 0 {
            if walk.is_finished() {
                let got = walk.await?.map(|a| a.material.fields);
                anyhow::bail!("the first fetch ended without queueing for its build: {got:?}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        // The holder's own refresh, from the source it holds.
        let refreshed = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            ws.engine
                .refresh_credential_source(&rs1, &cred, 1, &Chain::root()),
        )
        .await
        .context("the refresh waited on the other request's walk")??;
        // The other walk is still queued behind the holder, so the refresh did
        // not wait for it to end. Without this check, a refresh that waited
        // until a probe timeout ended the walk would pass too.
        anyhow::ensure!(
            !walk.is_finished(),
            "the refresh returned only once the other request's walk had ended"
        );
        anyhow::ensure!(
            refreshed.fields.get("token").map(String::as_str) != Some("v1"),
            "the refresh handed back the lapsed material"
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        anyhow::ensure!(
            refreshed.expires_at.is_some_and(|at| at > now + 60),
            "the refreshed material is fresh: {:?}",
            refreshed.expires_at
        );

        std::fs::write(&gate, "")?;
        holder.await??;
        // The build runs once the holder gives the slot back.
        let walked = walk.await??;
        if let T1Blocker::ToolSandbox = blocker {
            anyhow::ensure!(
                walked.material.fields.get("token").map(String::as_str) == Some("tool"),
                "the other request's walk did not win through the tool: {:?}",
                walked.material.fields.get("token")
            );
        }
        anyhow::Ok(())
    };
    tokio::time::timeout(NESTED_DEADLINE, scenario)
        .await
        .with_context(|| format!("hung: {:?}", ws.engine.resource_snapshot()))??;
    Ok(())
}

/// The two requests compete for the only cpu, at `-j 1`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refresh_is_fresh_while_another_requests_walk_waits_for_admission_j1() -> anyhow::Result<()>
{
    refresh_while_another_walk_waits_for_admission(
        &Workspace::with_parallelism(1),
        T1Blocker::Runner,
    )
    .await
}

/// The two requests compete for the only `sandbox` slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refresh_is_fresh_while_another_requests_walk_waits_for_admission_sandbox1()
-> anyhow::Result<()> {
    refresh_while_another_walk_waits_for_admission(&sandbox_pool_ws(1)?, T1Blocker::Runner).await
}

/// At `-j 1`, the other request waits to build its tool sandbox.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refresh_is_fresh_while_another_requests_walk_builds_its_tool_sandbox_j1()
-> anyhow::Result<()> {
    refresh_while_another_walk_waits_for_admission(
        &Workspace::with_parallelism(1),
        T1Blocker::ToolSandbox,
    )
    .await
}

/// With one `sandbox` slot, the other request waits to build its tool sandbox.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refresh_is_fresh_while_another_requests_walk_builds_its_tool_sandbox_sandbox1()
-> anyhow::Result<()> {
    refresh_while_another_walk_waits_for_admission(&sandbox_pool_ws(1)?, T1Blocker::ToolSandbox)
        .await
}

/// A credential's runner that depends on the credential's consumer is reported as a
/// dependency cycle. Without this, the build of the runner would wait on the
/// consumer that waits on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_runner_that_depends_on_its_consumer_is_a_cycle_error() -> anyhow::Result<()> {
    use heph::engine::{OutputMatcher, ResultOptions};

    let ws = Workspace::new();
    ws.write_build_file("r", &wrap_runner("r", r#"deps = {"u": ["//app:u"]},"#));
    ws.write_build_file(
        "auth",
        r#"
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"token\":\"x\"}'"],
                                 runner = "//r:r", fields = {"token": "token"})],
       present = {"env": {"T": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "u", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:c"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );

    let u = heph::htaddr::parse_addr("//app:u")?;
    let rs = ws.engine.new_state();
    let res = tokio::time::timeout(
        NESTED_DEADLINE,
        Arc::clone(&ws.engine).result_addr(
            Arc::clone(&rs),
            &u,
            OutputMatcher::All,
            &ResultOptions::default(),
        ),
    )
    .await
    .context("the consumer hung on its credential's runner, which depends on it")?;
    let err = expect_err(res, "a runner that depends on its consumer must fail");
    // A requested target's cycle is recorded as its own failure, so the run's
    // error is that record, and neither a probe timeout nor a skip.
    for (what, found) in [
        (
            "ProbeTimedOut",
            hcore::hmemoizer::find::<heph::engine::credential::ProbeTimedOut>(&err).is_some(),
        ),
        (
            "NoApplicableSourceError",
            hcore::hmemoizer::find::<heph::engine::credential::NoApplicableSourceError>(&err)
                .is_some(),
        ),
    ] {
        assert!(!found, "a cycle, not a {what}: {err:#}");
    }
    let failures = rs.take_failures();
    let [f] = failures.as_slice() else {
        panic!("one record, got {failures:#?}");
    };
    assert_eq!(f.culprit().to_string(), "//app:u");

    // The walk itself returns the typed error. On a request where the consumer
    // already reached the credential (`//app:u → //auth:c`), resolving the
    // source's runner closes the cycle. The walk fails with it and does not
    // skip the source.
    let c = heph::htaddr::parse_addr("//auth:c")?;
    let rs = ws.engine.new_state();
    let urs = rs.with_parent(u.clone());
    let spec = Arc::clone(&ws.engine).get_spec(urs.clone(), &c).await?;
    let def = hbuiltins::plugincredential::parse_declaration(&spec)?;
    let walk = tokio::time::timeout(NESTED_DEADLINE, ws.engine.walk_chain(&urs, &c, &def))
        .await
        .context("the walk hung on a runner that depends on the consumer")?;
    let err = expect_err(walk, "a walk whose runner closes a cycle must fail");
    let cycle = hcore::hmemoizer::find::<hplugin::error::CycleError>(&err)
        .unwrap_or_else(|| panic!("a CycleError, got: {err:#}"));
    let path: Vec<String> = cycle.path.iter().map(heph::htaddr::Addr::format).collect();
    for hop in ["//app:u", "//auth:c", "//r:r"] {
        assert!(path.iter().any(|p| p == hop), "{hop} in the cycle {path:?}");
    }
    Ok(())
}

/// Consumer `//app:u` and producer `//auth:fetch` both declare the exclusive
/// scratch slot `//s:s`, and `//auth:fetch` produces `//app:u`'s credential.
fn write_shared_scratch(ws: &htestkit::Workspace) {
    ws.write_build_file(
        "s",
        r#"target(name = "s", driver = "scratch", path = ".cache/t4")"#,
    );
    ws.write_build_file(
        "auth",
        r#"
target(name = "fetch", driver = "bash", cache = False, scratch = ["//s:s"],
       out = {"credential": "cred.json"},
       run = ["printf '{\"token\":\"scratched\",\"expires_in\":600}' > cred.json"])
target(name = "t", driver = "auth.credential", sources = ["//auth:fetch"],
       present = {"env": {"T": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "u", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], scratch = ["//s:s"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
}

/// In one request, the consumer does not hold its scratch slot while its
/// credential's producer, which needs that slot, builds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scratch_slot_shared_by_consumer_and_producer_finishes() -> anyhow::Result<()> {
    for j in [4, 1] {
        let ws = Workspace::with_parallelism(j);
        write_shared_scratch(&ws);
        let res = tokio::time::timeout(NESTED_DEADLINE, ws.run("//app:u"))
            .await
            .with_context(|| format!("-j {j}: the consumer hung on its own scratch slot"))??;
        assert_eq!(common::artifact_string(&res), "scratched", "-j {j}");
    }
    Ok(())
}

/// The same in two requests: the consumer in one, a plain run of the producer in
/// the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scratch_slot_shared_by_consumer_and_producer_finishes_across_requests()
-> anyhow::Result<()> {
    let ws = Arc::new(Workspace::new());
    write_shared_scratch(&ws);
    let consumer = tokio::spawn({
        let ws = Arc::clone(&ws);
        async move { ws.run("//app:u").await }
    });
    let plain = tokio::spawn({
        let ws = Arc::clone(&ws);
        async move { ws.run("//auth:fetch").await }
    });
    let (consumer, plain) = tokio::time::timeout(NESTED_DEADLINE, async {
        anyhow::Ok((consumer.await??, plain.await??))
    })
    .await
    .context("the consumer and the plain run hung on the shared scratch slot")??;
    assert_eq!(common::artifact_string(&consumer), "scratched");
    assert!(common::artifact_string(&plain).contains("scratched"));
    Ok(())
}

/// A credential's walk adds edges to the graph: to its runner, its nested
/// credential, its producer and the credentials that the producer's closure uses.
/// No key holds them. The consumer's def hash and `hashin` are the same whatever
/// the source of the credential is, and whether it was fetched or not. The
/// credential's key is the same on a first fetch and on a later hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn walk_edges_do_not_reach_the_consumers_hashin() -> anyhow::Result<()> {
    use heph::engine::credential::Chain;

    let ws = Workspace::new();
    ws.write_build_file("r", &wrap_runner("r", ""));
    ws.write_build_file(
        "app",
        r#"target(name = "u", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:c"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
    let present = r#"present = {"env": {"T": "${token}"}})"#;
    let rows = [
        (
            "plain",
            format!(
                r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"plain\"}}'"],
                                 fields = {{"token": "token"}})], {present}"#
            ),
        ),
        (
            "runner",
            format!(
                r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"runner\"}}'"],
                                 runner = "//r:r", fields = {{"token": "token"}})], {present}"#
            ),
        ),
        (
            "nested",
            format!(
                r#"target(name = "n", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"inner\"}}'"],
                                 fields = {{"token": "token"}})],
       present = {{"env": {{"N": "${{token}}"}}}})
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"nested\"}}'"],
                                 fields = {{"token": "token"}}, credentials = ["//auth:n"])],
       {present}"#
            ),
        ),
        (
            "producer",
            format!(
                r#"target(name = "fetch", driver = "bash", cache = False,
       out = {{"credential": "cred.json"}},
       run = ["printf '{{\"token\":\"producer\",\"expires_in\":600}}' > cred.json"])
target(name = "c", driver = "auth.credential", sources = ["//auth:fetch"], {present}"#
            ),
        ),
        (
            // A producer whose closure uses credentials: its own, and its
            // dep's. They reach the credential's key, never the consumer's.
            "closure",
            format!(
                r#"target(name = "n", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"own\"}}'"],
                                 fields = {{"token": "token"}})],
       present = {{"env": {{"N": "${{token}}"}}}})
target(name = "m", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"dep\"}}'"],
                                 fields = {{"token": "token"}})],
       present = {{"env": {{"M": "${{token}}"}}}})
target(name = "tool", driver = "bash", cache = False, credentials = ["//auth:m"],
       out = "t.txt", run = ["printf '%s' \"$M\" > t.txt"])
target(name = "fetch", driver = "bash", cache = False, credentials = ["//auth:n"],
       deps = [":tool"], out = {{"credential": "cred.json"}},
       run = ["test \"$N\" = own && test \"$(cat $SRC)\" = dep && printf '{{\"token\":\"closure\",\"expires_in\":600}}' > cred.json"])
target(name = "c", driver = "auth.credential", sources = ["//auth:fetch"], {present}"#
            ),
        ),
    ];

    let cred = heph::htaddr::parse_addr("//auth:c")?;
    let mut plain: Option<(Vec<u8>, String)> = None;
    for (row, build) in rows {
        ws.write_build_file("auth", &build);
        let engine = ws.reopen()?;
        let before = (
            def_hash(&engine, "//app:u").await?,
            hashin(&engine, "//app:u").await?,
        );

        // A first fetch, which walks and adds the edges. Then a run of the
        // consumer, and a hit on a new request.
        let first = tokio::time::timeout(
            NESTED_DEADLINE,
            engine.acquire_credential(&engine.new_state(), &cred, &Chain::root()),
        )
        .await
        .with_context(|| format!("{row}: the first fetch hung"))??;
        assert_eq!(first.material.fields["token"], row, "{row}");
        let res = Arc::clone(&engine)
            .result_addr(
                engine.new_state(),
                &heph::htaddr::parse_addr("//app:u")?,
                heph::engine::OutputMatcher::All,
                &heph::engine::ResultOptions::default(),
            )
            .await?;
        assert_eq!(common::artifact_string(&res), row, "{row}");
        let later = engine
            .acquire_credential(&engine.new_state(), &cred, &Chain::root())
            .await?;
        assert_eq!(
            first.key, later.key,
            "{row}: the key moved between a fetch and a hit"
        );

        let after = (
            def_hash(&engine, "//app:u").await?,
            hashin(&engine, "//app:u").await?,
        );
        assert_eq!(before, after, "{row}: the walk moved the consumer's key");
        match &plain {
            None => plain = Some(before),
            Some(p) => assert_eq!(
                *p, before,
                "{row}: the credential's source moved the consumer's key"
            ),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Flights: the walks and runs that concurrent fetches of a credential share
// ---------------------------------------------------------------------------

/// The files that a test uses to order its runs: a counter that each run appends
/// to, and a gate that the test opens.
struct Gates {
    dir: tempfile::TempDir,
}

impl Gates {
    fn new() -> anyhow::Result<Self> {
        Ok(Self {
            dir: tempfile::tempdir()?,
        })
    }
    fn path(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join(name)
    }
    fn runs(&self) -> usize {
        acquisitions(&self.path("counter"))
    }
    fn open(&self) -> anyhow::Result<()> {
        Ok(std::fs::write(self.path("gate"), "")?)
    }
    /// Opens the gate when dropped, so a test that fails before it opens the
    /// gate does not leave its gated scripts looping.
    fn open_on_drop(&self) -> OpenOnDrop {
        OpenOnDrop(self.path("gate"))
    }
    /// A shell line that counts its run, waits for the gate, then runs `then`.
    fn script(&self, then: &str) -> String {
        format!(
            "echo x >> '{c}'; while [ ! -e '{g}' ]; do sleep 0.02; done; {then}",
            c = self.path("counter").display(),
            g = self.path("gate").display(),
        )
    }
}

/// See [`Gates::open_on_drop`].
struct OpenOnDrop(std::path::PathBuf);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        // The gate's directory may already be gone. Nothing waits on it then.
        drop(std::fs::write(&self.0, ""));
    }
}

/// An `exec` credential named `name` running `script`, presented as `T`.
fn exec_cred(name: &str, script: &str) -> String {
    exec_cred_as(name, script, "T")
}

/// [`exec_cred`], presented as `var`.
fn exec_cred_as(name: &str, script: &str, var: &str) -> String {
    format!(
        r#"target(name = "{name}", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "{script}"], fields = {{"token": "token"}})],
       ttl = "10m", present = {{"env": {{"{var}": "${{token}}"}}}})
"#
    )
}

const PRINT_TOKEN: &str = r#"printf '{\"token\":\"v\"}'"#;

/// A consumer of `creds` (quoted addresses) that writes what `T` held.
fn consumer(name: &str, creds: &str, extra: &str) -> String {
    format!(
        r#"target(name = "{name}", driver = "bash", out = "o.txt", cache = False, {extra}
       credentials = [{creds}], run = ["printf '%s' \"$T\" > o.txt"])
"#
    )
}

/// A producer credential `//auth:c` from `//auth:p`, which runs `script` and then
/// writes the material. `p_extra` goes into the declaration of `//auth:p`.
fn producer_cred(ws: &htestkit::Workspace, script: &str, p_extra: &str) {
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "p", driver = "bash", cache = False, out = {{"credential": "cred.json"}}, {p_extra}
       run = ["{script}; printf '{{\"token\":\"p\",\"expires_in\":600}}' > cred.json"])
target(name = "c", driver = "auth.credential", sources = ["//auth:p"],
       present = {{"env": {{"T": "${{token}}"}}}})
"#
        ),
    );
}

fn addr(s: &str) -> heph::htaddr::Addr {
    heph::htaddr::parse_addr(s).expect("a test address")
}

type Run = tokio::task::JoinHandle<anyhow::Result<()>>;

/// `addr`'s result on `rs`, as its own task.
fn spawn_result(
    ws: &htestkit::Workspace,
    rs: &Arc<heph::engine::request_state::RequestState>,
    target: &str,
) -> Run {
    let (engine, rs, target) = (Arc::clone(&ws.engine), Arc::clone(rs), addr(target));
    tokio::spawn(async move {
        engine
            .result_addr(
                rs,
                &target,
                heph::engine::OutputMatcher::All,
                &heph::engine::ResultOptions::default(),
            )
            .await
            .map(drop)
    })
}

/// `cred`'s acquisition on `rs`, from the root chain, as its own task.
fn spawn_acquire(
    ws: &htestkit::Workspace,
    rs: &Arc<heph::engine::request_state::RequestState>,
    cred: &str,
) -> Run {
    let (engine, rs, cred) = (Arc::clone(&ws.engine), Arc::clone(rs), addr(cred));
    tokio::spawn(async move {
        engine
            .acquire_credential(&rs, &cred, &heph::engine::credential::Chain::root())
            .await
            .map(drop)
    })
}

/// Poll `cond` until it holds. [`deadline`] limits the wait.
async fn until(mut cond: impl FnMut() -> bool) {
    while !cond() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

async fn deadline<F: std::future::Future<Output = anyhow::Result<()>>>(
    ws: &htestkit::Workspace,
    scenario: F,
) -> anyhow::Result<()> {
    tokio::time::timeout(NESTED_DEADLINE, scenario)
        .await
        .with_context(|| format!("hung: {:?}", ws.engine.resource_snapshot()))?
}

fn is_cancelled(e: &anyhow::Error) -> bool {
    hcore::hmemoizer::find::<hplugin::error::CancelledError>(e).is_some()
}

/// In one request, `//app:u` declares `//auth:c`, whose source is `//auth:p`, which
/// depends on `//app:u`. The walk of `//auth:c` resolves `//auth:p` on the edges of
/// `//auth:c`, so the loop is a `CycleError`, not a wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cycle_through_the_producer_is_a_cycle_error() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    producer_cred(&ws, "true", r#"deps = ["//app:u"],"#);
    ws.write_build_file("app", &consumer("u", r#""//auth:c""#, ""));
    deadline(&ws, async {
        // The run fails, and the failure is recorded as `//app:u`'s own: a
        // `TargetFailure`. It holds a compacted diagnostic, not the typed
        // `CycleError`.
        spawn_result(&ws, &ws.engine.new_state(), "//app:u")
            .await?
            .expect_err("a cycle through the producer fails");
        // The acquisition itself returns the typed error: on a request where
        // `//app:u` already reached `//auth:c`, resolving `//auth:p` closes the
        // cycle.
        let u = addr("//app:u");
        let urs = ws.engine.new_state().with_parent(u.clone());
        let err = ws
            .engine
            .acquire_credential(
                &urs,
                &addr("//auth:c"),
                &heph::engine::credential::Chain::for_consumer(&u),
            )
            .await
            .map(drop)
            .expect_err("a cycle through the producer fails the acquisition");
        let cycle = hcore::hmemoizer::find::<hplugin::error::CycleError>(&err)
            .with_context(|| format!("a CycleError, got: {err:#}"))?;
        anyhow::ensure!(
            cycle.path.contains(&addr("//auth:p")),
            "the cycle passes through the producer: {:?}",
            cycle.path
        );
        Ok(())
    })
    .await
}

/// One request has two consumers of a credential whose command fails once both
/// wait on it. There is one walk and one run, and both consumers get its error.
/// Without this, the second consumer probes and runs the command again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_walk_is_not_repeated_for_a_second_consumer() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    ws.write_build_file("auth", &exec_cred("c", &g.script("exit 3")));
    ws.write_build_file(
        "app",
        &(consumer("u1", r#""//auth:c""#, "") + &consumer("u2", r#""//auth:c""#, "")),
    );
    let c = addr("//auth:c");
    deadline(&ws, async {
        let rs = ws.engine.new_state();
        let (r1, r2) = (
            spawn_result(&ws, &rs, "//app:u1"),
            spawn_result(&ws, &rs, "//app:u2"),
        );
        until(|| ws.engine.credential_waiters_for_test(&c) == 2).await;
        g.open()?;
        for r in [r1, r2] {
            r.await?.expect_err("both consumers get the failure");
        }
        anyhow::ensure!(g.runs() == 1, "one command run, got {}", g.runs());
        let walks = ws.engine.credential_walks_for_test();
        anyhow::ensure!(walks == 1, "one walk, got {walks}");
        anyhow::ensure!(ws.engine.credential_flights_for_test() == 0);
        Ok(())
    })
    .await
}

/// While the producer run of one request waits on a gate, a second request runs its
/// own walk and joins that run, so `//auth:p` runs once. The graph of the second
/// request must hold the edge `//auth:c → //auth:p`, and not an edge from the
/// consumer to `//auth:p`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_request_runs_its_own_walk_and_joins_the_producer_run() -> anyhow::Result<()> {
    use heph::engine::credential_flight::Phase;
    let ws = sandbox_pool_ws(8)?;
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    producer_cred(&ws, &g.script("true"), "");
    ws.write_build_file(
        "app",
        &(consumer("u1", r#""//auth:c""#, "") + &consumer("u2", r#""//auth:c""#, "")),
    );
    let (c, p) = (addr("//auth:c"), addr("//auth:p"));
    deadline(&ws, async {
        let r1 = spawn_result(&ws, &ws.engine.new_state(), "//app:u1");
        until(|| g.runs() == 1).await;
        anyhow::ensure!(ws.engine.credential_phase_for_test(&c) == Some(Phase::Running));
        let rs2 = ws.engine.new_state();
        let r2 = spawn_result(&ws, &rs2, "//app:u2");
        until(|| ws.engine.credential_waiters_for_test(&c) == 2).await;
        anyhow::ensure!(
            rs2.has_edge_for_test(&c, &p),
            "the second request's own walk put C → P on its graph"
        );
        g.open()?;
        r1.await??;
        r2.await??;
        anyhow::ensure!(g.runs() == 1, "P ran once, got {}", g.runs());
        Ok(())
    })
    .await
}

/// A target with no credentials starts no walk and no flight. Neither does a
/// consumer whose credential the process already holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_credential_target_touches_no_walk_state() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    g.open()?;
    ws.write_build_file("auth", &exec_cred("c", &g.script(PRINT_TOKEN)));
    ws.write_build_file(
        "app",
        &(r#"target(name = "plain", driver = "bash", out = "o.txt", cache = False, run = ["echo > o.txt"])
"#
        .to_owned()
            + &consumer("u1", r#""//auth:c""#, "")
            + &consumer("u2", r#""//auth:c""#, "")),
    );
    deadline(&ws, async {
        spawn_result(&ws, &ws.engine.new_state(), "//app:plain").await??;
        anyhow::ensure!(
            ws.engine.credential_walks_for_test() == 0,
            "no walk for a plain target"
        );
        anyhow::ensure!(ws.engine.credential_flights_for_test() == 0);
        spawn_result(&ws, &ws.engine.new_state(), "//app:u1").await??;
        let warm = ws.engine.credential_walks_for_test();
        spawn_result(&ws, &ws.engine.new_state(), "//app:u2").await??;
        anyhow::ensure!(
            ws.engine.credential_walks_for_test() == warm,
            "a warm hit in A walks nothing"
        );
        anyhow::ensure!(ws.engine.credential_flights_for_test() == 0);
        anyhow::ensure!(g.runs() == 1);
        Ok(())
    })
    .await
}

/// The creator of a command flight is cancelled while another request waits on it.
/// The command keeps running, it runs once, and the waiter gets the material.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_the_creator_of_a_command_flight_with_a_waiter() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    ws.write_build_file("auth", &exec_cred("c", &g.script(PRINT_TOKEN)));
    let c = addr("//auth:c");
    deadline(&ws, async {
        let rs1 = ws.engine.new_state();
        let r1 = spawn_acquire(&ws, &rs1, "//auth:c");
        until(|| g.runs() == 1).await;
        let r2 = spawn_acquire(&ws, &ws.engine.new_state(), "//auth:c");
        until(|| ws.engine.credential_waiters_for_test(&c) == 2).await;
        rs1.ctoken().cancel();
        let e = r1.await?.expect_err("the creator was cancelled");
        anyhow::ensure!(is_cancelled(&e), "{e:#}");
        g.open()?;
        r2.await??;
        anyhow::ensure!(g.runs() == 1, "the command ran once, got {}", g.runs());
        anyhow::ensure!(ws.engine.credential_flights_for_test() == 0);
        Ok(())
    })
    .await
}

/// The only waiter of a command flight is cancelled. The command's process is
/// killed, nothing is stored or remembered, and the next fetch runs the command
/// again. If the flight left its file lock held, that fetch would wait forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_the_sole_waiter_kills_the_command() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    let pid = g.path("pid");
    // The first run records its pid and never ends. The second answers.
    ws.write_build_file(
        "auth",
        &exec_cred(
            "c",
            &format!(
                "echo x >> '{c}'; if [ $(wc -l < '{c}') = 1 ]; then echo $$ > '{p}'; while :; do sleep 0.02; done; fi; {PRINT_TOKEN}",
                c = g.path("counter").display(),
                p = pid.display(),
            ),
        ),
    );
    deadline(&ws, async {
        let rs = ws.engine.new_state();
        let r = spawn_acquire(&ws, &rs, "//auth:c");
        until(|| std::fs::read_to_string(&pid).is_ok_and(|s| s.ends_with('\n'))).await;
        let pid = std::fs::read_to_string(&pid)?.trim().to_owned();
        rs.ctoken().cancel();
        let e = r.await?.expect_err("the sole waiter was cancelled");
        anyhow::ensure!(is_cancelled(&e), "{e:#}");
        anyhow::ensure!(ws.engine.credential_flights_for_test() == 0);
        until(|| {
            !std::process::Command::new("kill")
                .args(["-0", &pid])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
        .await;
        spawn_acquire(&ws, &ws.engine.new_state(), "//auth:c").await??;
        anyhow::ensure!(g.runs() == 2, "the next fetch ran again, got {}", g.runs());
        Ok(())
    })
    .await
}

/// One request is cancelled while its walk waits on the runner that the first
/// source probes under. This does not affect the walk of a second request, which
/// builds the runner and gets the material.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_during_b() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    ws.write_build_file(
        "r",
        &format!(
            r#"
target(name = "r", driver = "bash", out = "runner.json", cache = False,
       run = """{script}
cat > $OUT <<'JSON'
{{"version": 1, "fingerprint": "fp-r", "runner": "wrap", "config": {{"prefix": ["/usr/bin/env"]}}}}
JSON""")
"#,
            script = g.script("true"),
        ),
    );
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "c", driver = "auth.credential",
       sources = [
           heph.auth.exec(["heph-c3-absent-program"], runner = "//r:r", fields = {{"token": "token"}}),
           heph.auth.exec(["sh", "-c", "{PRINT_TOKEN}"], fields = {{"token": "token"}}),
       ],
       present = {{"env": {{"T": "${{token}}"}}}})
"#
        ),
    );
    let c = addr("//auth:c");
    deadline(&ws, async {
        let rs1 = ws.engine.new_state();
        let r1 = spawn_acquire(&ws, &rs1, "//auth:c");
        let r2 = spawn_acquire(&ws, &ws.engine.new_state(), "//auth:c");
        until(|| g.runs() >= 1 && ws.engine.credential_walks_for_test() == 2).await;
        anyhow::ensure!(
            ws.engine.credential_phase_for_test(&c).is_none(),
            "no flight yet"
        );
        rs1.ctoken().cancel();
        let e = r1.await?.expect_err("the request was cancelled");
        anyhow::ensure!(is_cancelled(&e), "{e:#}");
        g.open()?;
        r2.await??;
        Ok(())
    })
    .await
}

/// The owner of a producer flight leaves while a joiner waits: it is dropped when
/// `abort` is true, and cancelled otherwise. The flight ends `Cancelled`. The
/// joiner starts again from the beginning as the new owner, and `//auth:p` runs
/// again. Nothing of the first run is remembered, and its process is gone, not
/// left running on the owner's state.
///
/// The run of `//auth:p` holds its worker thread while its process lives, because
/// on macOS `exec` waits for output in a `block_in_place`. So the abort of a
/// dropped owner alone does not stop the process, and the joiner would hang. The
/// run of a cancelled owner must not pass its own cancellation to the joiner.
async fn a_producer_flights_owner_leaves(abort: bool) -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    let pids = g.path("pids");
    producer_cred(
        &ws,
        &format!("echo $$ >> '{}'; {}", pids.display(), g.script("true")),
        "",
    );
    let c = addr("//auth:c");
    deadline(&ws, async {
        let rs1 = ws.engine.new_state();
        let r1 = spawn_acquire(&ws, &rs1, "//auth:c");
        until(|| g.runs() == 1).await;
        let r2 = spawn_acquire(&ws, &ws.engine.new_state(), "//auth:c");
        until(|| ws.engine.credential_waiters_for_test(&c) == 2).await;
        if abort {
            r1.abort();
            anyhow::ensure!(r1.await.is_err_and(|e| e.is_cancelled()));
        } else {
            rs1.ctoken().cancel();
            let e = r1.await?.expect_err("the owner was cancelled");
            anyhow::ensure!(is_cancelled(&e), "{e:#}");
        }
        until(|| g.runs() == 2).await;
        // Nothing of the first run is left on the owner's state: its process is
        // gone before the test opens the gate that the new owner's run waits on.
        let first = std::fs::read_to_string(&pids)?
            .lines()
            .next()
            .context("P's first run recorded its pid")?
            .parse::<u32>()
            .context("P's first run's pid")?
            .to_string();
        until(|| {
            !std::process::Command::new("kill")
                .args(["-0", &first])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
        .await;
        g.open()?;
        r2.await??;
        anyhow::ensure!(
            g.runs() == 2,
            "P ran again for the new owner, got {}",
            g.runs()
        );
        anyhow::ensure!(ws.engine.credential_flights_for_test() == 0);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_producer_flights_cancelled_owner_hands_over() -> anyhow::Result<()> {
    a_producer_flights_owner_leaves(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_producer_flights_dropped_owner_hands_over() -> anyhow::Result<()> {
    a_producer_flights_owner_leaves(true).await
}

/// A producer flight may reach the engine only through the execution of its own
/// producer. If it waited on another target, every joiner would wait on it too. A
/// debug assertion checks this, so the test exists only in debug builds. CI runs
/// the dev profile, where the assertion is on.
///
/// Here the flight calls `result_addr` of another target after it took the
/// producer's lock, and the assertion fires inside the flight. The owner's task
/// and the joiner's both get a `FlightPanicked` with the assertion's message,
/// whichever of them polled the flight when it fired.
#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_producer_flight_trips_on_a_foreign_engine_edge() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    producer_cred(&ws, "true", "");
    ws.write_build_file(
        "app",
        r#"target(name = "other", driver = "bash", out = "o.txt", cache = False, run = ["echo > o.txt"])"#,
    );
    let c = addr("//auth:c");
    let hook_c = c.clone();
    ws.engine
        .set_producer_flight_hook_for_test(Arc::new(move |engine, rs| {
            let c = hook_c.clone();
            Box::pin(async move {
                until(|| engine.credential_waiters_for_test(&c) == 2).await;
                let other = addr("//app:other");
                // The assertion fires at the call, inside the flight's poll.
                drop(
                    Arc::clone(&engine)
                        .result_addr(
                            rs,
                            &other,
                            heph::engine::OutputMatcher::All,
                            &heph::engine::ResultOptions::default(),
                        )
                        .await,
                );
            })
        }));
    deadline(&ws, async {
        let a = spawn_acquire(&ws, &ws.engine.new_state(), "//auth:c");
        let b = spawn_acquire(&ws, &ws.engine.new_state(), "//auth:c");
        for r in [a, b] {
            let e = r.await?.expect_err("the flight panicked");
            let p = hcore::hmemoizer::find::<heph::engine::credential_flight::FlightPanicked>(&e)
                .with_context(|| format!("a FlightPanicked, got: {e:#}"))?;
            anyhow::ensure!(
                p.message.starts_with("the producer flight for "),
                "{}",
                p.message
            );
        }
        anyhow::ensure!(ws.engine.credential_flights_for_test() == 0);
        Ok(())
    })
    .await
}

/// The execution of the flight's own producer passes that assertion. The walk
/// resolved the producer's deps before the flight. The producer also declares a
/// credential of its own, which its execution acquires inside the flight.
#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_producer_flights_own_execute_passes_the_assertion() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    g.open()?;
    producer_cred(
        &ws,
        "test -n \\\"$T\\\"",
        r#"deps = ["//dep:d"], credentials = ["//inner:d"],"#,
    );
    ws.write_build_file("inner", &exec_cred("d", &g.script(PRINT_TOKEN)));
    ws.write_build_file(
        "dep",
        r#"target(name = "d", driver = "bash", out = "d.txt", cache = False, run = ["echo > d.txt"])"#,
    );
    ws.write_build_file("app", &consumer("u", r#""//auth:c""#, ""));
    deadline(&ws, async {
        spawn_result(&ws, &ws.engine.new_state(), "//app:u").await??;
        anyhow::ensure!(g.runs() == 1, "P's own credential was acquired");
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------
// Refresh: a lapsed credential is acquired again from the source that gave it
// ---------------------------------------------------------------------------

/// A credential `name` whose exec source counts its runs in `counter`,
/// yields `token`, lives `ttl`, needs `creds` (quoted addresses) and is
/// presented as `var`.
///
/// A credential that these tests let lapse must live at least 6s. The engine rounds
/// its expiry down to the whole second and keeps half of the lifetime as a margin,
/// so with 6s it is usable for 2.5–3s after it is acquired. A slow CI runner needs
/// that time to start the command that presents it. With 2s, which leaves 0.5–1s,
/// a session can lapse before the role's command reads it.
fn counted_exec(
    name: &str,
    counter: &std::path::Path,
    token: &str,
    ttl: &str,
    creds: &str,
    var: &str,
) -> String {
    format!(
        r#"target(name = "{name}", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{c}'; printf '{{\"token\":\"{token}\"}}'"],
           fields = {{"token": "token"}}, credentials = [{creds}])],
       ttl = "{ttl}", present = {{"env": {{"{var}": "${{token}}"}}}})
"#,
        c = counter.display()
    )
}

/// Wait until `a`'s material is not usable any more, then one second longer. Then
/// material that was acquired before it with the same lifetime has lapsed too,
/// however the expiry was rounded to a whole second.
async fn until_lapsed(a: &heph::engine::credential::Acquired) {
    while a
        .material
        .usable_at(std::time::SystemTime::now(), a.acquired_at)
    {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
}

/// A role is acquired with a session, as with SSO, and both have lapsed. The role's
/// refresh first refreshes the session from its kept resolution, then runs the
/// role's command. Each command runs once, the material is fresh, and there is no
/// walk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_nested_refresh_starts_the_inner_refresh_when_both_lapsed() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    let (sess, role_runs) = (ws.dir.path().join("sess"), ws.dir.path().join("role"));
    ws.write_build_file(
        "auth",
        &(counted_exec("sess", &sess, "s", "6s", "", "S")
            + &counted_exec("role", &role_runs, "r", "6s", r#""//auth:sess""#, "R")),
    );
    let role = addr("//auth:role");
    let root = heph::engine::credential::Chain::root();
    deadline(&ws, async {
        let first = ws
            .engine
            .acquire_credential(&ws.engine.new_state(), &role, &root)
            .await?;
        anyhow::ensure!(
            (acquisitions(&sess), acquisitions(&role_runs)) == (1, 1),
            "one run of each, got {:?}",
            (acquisitions(&sess), acquisitions(&role_runs))
        );
        until_lapsed(&first).await;
        let walks = ws.engine.credential_walks_for_test();
        let m = ws
            .engine
            .refresh_credential_source(&ws.engine.new_state(), &role, 0, &root)
            .await?;
        anyhow::ensure!(m.fields.get("token").map(String::as_str) == Some("r"));
        anyhow::ensure!(
            (acquisitions(&sess), acquisitions(&role_runs)) == (2, 2),
            "one session command and one role command, got {:?}",
            (acquisitions(&sess), acquisitions(&role_runs))
        );
        anyhow::ensure!(
            ws.engine.credential_walks_for_test() == walks,
            "a refresh walks nothing"
        );
        Ok(())
    })
    .await
}

/// The source of the role's session is a producer target, and both have lapsed. The
/// role's refresh returns `RefreshCannot` for the session at once, because a
/// refresh cannot run a target source. The producer does not run again, nothing
/// queues for the single `sandbox` slot, and there is no walk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_nested_refresh_never_walks() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(1)?;
    let (p_runs, role_runs) = (ws.dir.path().join("p"), ws.dir.path().join("role"));
    ws.write_build_file(
        "auth",
        &(format!(
            r#"
target(name = "p", driver = "bash", cache = False, out = {{"credential": "cred.json"}},
       run = ["echo x >> '{p}'; printf '{{\"token\":\"n\",\"expires_in\":6}}' > cred.json"])
target(name = "n", driver = "auth.credential", sources = ["//auth:p"],
       present = {{"env": {{"N": "${{token}}"}}}})
"#,
            p = p_runs.display()
        ) + &counted_exec("role", &role_runs, "r", "6s", r#""//auth:n""#, "R")),
    );
    let role = addr("//auth:role");
    let root = heph::engine::credential::Chain::root();
    deadline(&ws, async {
        let first = ws
            .engine
            .acquire_credential(&ws.engine.new_state(), &role, &root)
            .await?;
        anyhow::ensure!(
            (acquisitions(&p_runs), acquisitions(&role_runs)) == (1, 1),
            "one run of each, got {:?}",
            (acquisitions(&p_runs), acquisitions(&role_runs))
        );
        until_lapsed(&first).await;
        let walks = ws.engine.credential_walks_for_test();
        let err = ws
            .engine
            .refresh_credential_source(&ws.engine.new_state(), &role, 0, &root)
            .await
            .expect_err("a nested target source cannot refresh in place");
        let cannot = hcore::hmemoizer::find::<heph::engine::credential::RefreshCannot>(&err)
            .with_context(|| format!("a RefreshCannot, got: {err:#}"))?;
        anyhow::ensure!(cannot.credential == addr("//auth:n"), "{err:#}");
        anyhow::ensure!(
            cannot.why == heph::engine::credential::CannotRefresh::TargetSource,
            "{err:#}"
        );
        anyhow::ensure!(
            (acquisitions(&p_runs), acquisitions(&role_runs)) == (1, 1),
            "nothing ran again"
        );
        anyhow::ensure!(queued(&ws) == 0, "nothing queued for the slot");
        anyhow::ensure!(ws.engine.credential_walks_for_test() == walks);
        Ok(())
    })
    .await
}

/// Two sources need the same credential, each after a different other credential.
/// The key of the credential before it is part of the chain, so it is acquired
/// under two chain keys, with one walk and one run under each. A second fetch
/// under the same chain walks nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn distinct_chain_keys_walk_twice() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    let d = ws.dir.path();
    let runs = |n: &str| d.join(n);
    let c_runs = runs("c");
    ws.write_build_file(
        "auth",
        &[
            counted_exec("c", &c_runs, "c", "10m", "", "C"),
            counted_exec("x", &runs("x"), "x", "10m", "", "X"),
            counted_exec("y", &runs("y"), "y", "10m", "", "Y"),
            counted_exec(
                "a",
                &runs("a"),
                "a",
                "10m",
                r#""//auth:x", "//auth:c""#,
                "A",
            ),
            counted_exec(
                "b",
                &runs("b"),
                "b",
                "10m",
                r#""//auth:y", "//auth:c""#,
                "B",
            ),
        ]
        .concat(),
    );
    let root = heph::engine::credential::Chain::root();
    deadline(&ws, async {
        for parent in ["//auth:a", "//auth:b"] {
            ws.engine
                .acquire_credential(&ws.engine.new_state(), &addr(parent), &root)
                .await?;
        }
        anyhow::ensure!(
            acquisitions(&c_runs) == 2,
            "c under x's key and under y's, got {}",
            acquisitions(&c_runs)
        );
        let walks = ws.engine.credential_walks_for_test();
        anyhow::ensure!(walks == 6, "a, x, c, b, y, c, got {walks}");
        ws.engine
            .acquire_credential(&ws.engine.new_state(), &addr("//auth:a"), &root)
            .await?;
        anyhow::ensure!(ws.engine.credential_walks_for_test() == walks);
        anyhow::ensure!(acquisitions(&c_runs) == 2);
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------
// A plain run of a producer beside its consumer, a refresh whose input lapses,
// and lapsed material refreshed in place or after giving back the pools
// ---------------------------------------------------------------------------

/// `//app:u1` and `//app:u2` declare `//auth:c`, whose source is `//auth:p`, which
/// depends on `//app:u2`. `//app:u2` also declares `//a:g`, whose command waits on
/// a gate. Two requests run at once, and both must fail, not hang:
///
/// - A plain run of `//auth:p` reaches `//app:u2`. The build of `//app:u2` is
///   refused before it takes its lock. So `//a:g` never runs, and the other request
///   has no lock of `//app:u2` to wait on.
/// - The acquisition of `//auth:c` for `//app:u1` walks the metadata of `//auth:p`
///   and reaches the edge `//app:u2 → //auth:c`. It fails with a `CycleError` whose
///   path is `//auth:c → //app:u2 → //auth:c`.
///
/// The plain run reports a `TargetFailure` of `//auth:p`, which does not hold the
/// typed `CycleError`. The test gets that one from a walk of `//auth:c` on the same
/// request, with `//app:u2` as the parent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plain_run_of_the_producer_racing_a_consumer_is_two_cycle_errors() -> anyhow::Result<()> {
    use heph::engine::credential::Chain;
    let ws = sandbox_pool_ws(8)?;
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    producer_cred(&ws, "true", r#"deps = ["//app:u2"],"#);
    // `//a:g` sorts before `//auth:c`, so `//app:u2` acquires `//a:g` first.
    let g_done = g.path("done");
    ws.write_build_file(
        "a",
        &exec_cred_as(
            "g",
            &g.script(&format!("touch '{}'; {PRINT_TOKEN}", g_done.display())),
            "G",
        ),
    );
    ws.write_build_file(
        "app",
        &(consumer("u1", r#""//auth:c""#, "") + &consumer("u2", r#""//a:g", "//auth:c""#, "")),
    );
    let (c, p, u1, u2) = (
        addr("//auth:c"),
        addr("//auth:p"),
        addr("//app:u1"),
        addr("//app:u2"),
    );
    // The walk closes the loop on the credential edge of `//app:u2`, so the path
    // names both `//auth:c` and `//app:u2`. A wait would not reach these hops.
    let through =
        |cycle: &hplugin::error::CycleError| [&c, &u2].iter().all(|hop| cycle.path.contains(hop));
    let scenario = deadline(&ws, async {
        let rs2 = ws.engine.new_state();
        let r2 = spawn_result(&ws, &rs2, "//auth:p");

        let rs1 = ws.engine.new_state().with_parent(u1.clone());
        let r1 = tokio::spawn({
            let (engine, rs1, c, u1) = (
                Arc::clone(&ws.engine),
                Arc::clone(&rs1),
                c.clone(),
                u1.clone(),
            );
            async move {
                engine
                    .acquire_credential(&rs1, &c, &Chain::for_consumer(&u1))
                    .await
                    .map(drop)
            }
        });
        until(|| r1.is_finished()).await;
        anyhow::ensure!(
            rs1.has_edge_for_test(&c, &p),
            "the acquisition's walk put C → P on its graph"
        );
        let err = expect_err(r1.await?, "the acquisition's walk closes the cycle");
        let cycle = hcore::hmemoizer::find::<hplugin::error::CycleError>(&err)
            .with_context(|| format!("the acquisition: a CycleError, got: {err:#}"))?;
        anyhow::ensure!(
            through(cycle),
            "the acquisition's cycle runs through //app:u2: {:?}",
            cycle.path
        );

        let err = expect_err(r2.await?, "the plain run reaches a cycle");
        anyhow::ensure!(
            g.runs() == 0,
            "//app:u2 is refused before its build fetches anything"
        );
        anyhow::ensure!(
            hcore::hmemoizer::find::<hplugin::error::CycleError>(&err).is_none(),
            "a TargetFailure holds no chain"
        );
        // A cycle that reaches the requested target is recorded as that
        // target's own failure: `//auth:p`'s, not `//app:u2`'s.
        let failures = rs2.take_failures();
        anyhow::ensure!(
            failures.iter().map(|f| &f.addr).eq([&p]),
            "one failure, P's: {:?}",
            failures.iter().map(|f| &f.addr).collect::<Vec<_>>()
        );
        let err = expect_err(
            ws.engine
                .acquire_credential(&rs2.with_parent(u2.clone()), &c, &Chain::for_consumer(&u2))
                .await
                .map(drop),
            "a walk on the plain run's request closes the cycle",
        );
        let cycle = hcore::hmemoizer::find::<hplugin::error::CycleError>(&err)
            .with_context(|| format!("the plain run: a CycleError, got: {err:#}"))?;
        anyhow::ensure!(
            through(cycle),
            "the plain run's cycle runs through //app:u2: {:?}",
            cycle.path
        );
        Ok(())
    })
    .await;
    // Open the gate on a failure too, and wait until the command of `//a:g` is
    // past it. The gate is in a tempdir that is removed when the test returns,
    // and a command that still waits for it would block the runtime's shutdown
    // forever.
    g.open()?;
    let stuck = g.runs() > 0
        && tokio::time::timeout(
            std::time::Duration::from_secs(10),
            until(|| g_done.exists()),
        )
        .await
        .is_err();
    scenario?;
    anyhow::ensure!(!stuck, "G's command stayed at its gate");
    Ok(())
}

/// A role that lives 6s is acquired with a session that lives 16s, and the role
/// lapses first. The flight of its refresh waits for the role's cross-process lock,
/// which a second lock on the same directory holds until the session has lapsed
/// too.
///
/// Once it has the lock, the flight finds the session lapsed and ends
/// `InputsLapsed`. The refresh then starts again: it refreshes the session from its
/// kept resolution, and runs the role's command in a new flight. Each command runs
/// once more, and there is no walk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refresh_whose_nested_input_lapses_never_walks() -> anyhow::Result<()> {
    use heph::engine::credential::{Chain, CredentialLock};
    use heph::engine::credential_flight::Phase;
    let ws = sandbox_pool_ws(8)?;
    let (n_runs, c_runs) = (ws.dir.path().join("n"), ws.dir.path().join("c"));
    ws.write_build_file(
        "auth",
        &(counted_exec("n", &n_runs, "s", "16s", "", "N")
            + &counted_exec("c", &c_runs, "r", "6s", r#""//auth:n""#, "R")),
    );
    let (c, n) = (addr("//auth:c"), addr("//auth:n"));
    let root = Chain::root();
    deadline(&ws, async {
        let first = ws
            .engine
            .acquire_credential(&ws.engine.new_state(), &c, &root)
            .await?;
        // The session under the root chain is the one that the role's source
        // holds, so this runs nothing.
        let inner = ws
            .engine
            .acquire_credential(&ws.engine.new_state(), &n, &root)
            .await?;
        anyhow::ensure!(
            (acquisitions(&n_runs), acquisitions(&c_runs)) == (1, 1),
            "one run of each, got {:?}",
            (acquisitions(&n_runs), acquisitions(&c_runs))
        );
        until_lapsed(&first).await;
        anyhow::ensure!(
            inner
                .material
                .usable_at(std::time::SystemTime::now(), inner.acquired_at),
            "N outlives C"
        );

        let lock = CredentialLock::new(
            heph::engine::LockBackend::Fs,
            ws.engine.home.join("lock").join("auth"),
        );
        let held = lock.write(&first.key).await?;
        let walks = ws.engine.credential_walks_for_test();
        let refresh = tokio::spawn({
            let (engine, c) = (Arc::clone(&ws.engine), c.clone());
            async move {
                engine
                    .refresh_credential_source(&engine.new_state(), &c, 0, &Chain::root())
                    .await
            }
        });
        until(|| ws.engine.credential_phase_for_test(&c) == Some(Phase::AwaitingOtherProcess))
            .await;
        until_lapsed(&inner).await;
        drop(held);

        let m = refresh.await??;
        anyhow::ensure!(m.fields.get("token").map(String::as_str) == Some("r"));
        anyhow::ensure!(
            (acquisitions(&n_runs), acquisitions(&c_runs)) == (2, 2),
            "one more run of each, got {:?}",
            (acquisitions(&n_runs), acquisitions(&c_runs))
        );
        anyhow::ensure!(
            ws.engine.credential_walks_for_test() == walks,
            "a refresh walks nothing"
        );
        Ok(())
    })
    .await
}

/// A producer credential `//auth:t` from `//auth:p`, whose first run writes
/// material that lapses three seconds later (the expiry goes to `expiry`) and
/// whose later runs write material that lives ten minutes. Each run counts
/// itself in `counter`.
fn lapsing_once_producer(counter: &std::path::Path, expiry: &std::path::Path) -> String {
    format!(
        r#"
target(name = "p", driver = "bash", cache = False, out = {{"credential": "cred.json"}},
       run = ["echo x >> '{c}'; n=$(($(wc -l < '{c}'))); if [ \"$n\" = 1 ]; then e=$(($(date +%s)+3)); echo $e > '{e}'; printf '{{\"token\":\"v%s\",\"expires_at\":\"%s\"}}' \"$n\" \"$e\" > cred.json; else printf '{{\"token\":\"v%s\",\"expires_in\":600}}' \"$n\" > cred.json; fi"])
target(name = "t", driver = "auth.credential", sources = ["//auth:p"],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
        c = counter.display(),
        e = expiry.display(),
    )
}

/// `//app:c` holds `//auth:t` (written by `auth`, from a counter and an
/// expiry file) and queues for the one-slot `gate` pool behind
/// `//app:hold`. `//app:x` queues behind it. The gate opens once `//auth:t` has
/// lapsed, so `//app:c` is admitted with lapsed material. Returns the order in
/// which `//app:c` and `//app:x` ran, and how often `//auth:t`'s source ran.
async fn lapsed_once_admitted(
    auth: fn(&std::path::Path, &std::path::Path) -> String,
) -> anyhow::Result<(Vec<String>, usize)> {
    let (order, runs, c) = lapsed_once_admitted_with(auth, false).await?;
    c?;
    Ok((order, runs))
}

/// [`lapsed_once_admitted`], but it returns `//app:c`'s outcome and does not fail
/// on it. With `scratch`, `//app:c` and `//app:x` both declare the scratch slot
/// `//s:s`, and `auth`'s source may declare it too. `//app:x` then waits on that
/// slot, not on the `gate` pool, while `//app:c` holds it.
async fn lapsed_once_admitted_with(
    auth: fn(&std::path::Path, &std::path::Path) -> String,
    scratch: bool,
) -> anyhow::Result<(Vec<String>, usize, anyhow::Result<()>)> {
    let ws = Arc::new(pools_ws(&[("gate", 1)])?);
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    let (started, order) = (g.path("started"), g.path("order"));
    let (counter, expiry) = (g.path("acquisitions"), g.path("expiry"));
    ws.write_build_file("auth", &auth(&counter, &expiry));
    ws.write_build_file(
        "s",
        r#"target(name = "s", driver = "scratch", path = ".cache/t37")"#,
    );
    let ran = |name: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", out = "o.txt", cache = False,
       resources = {{"gate": 1}}, credentials = [{creds}], scratch = [{scratch}],
       run = ["echo {name} >> '{order}'; printf '%s' \"${{T:-}}\" > o.txt"])
"#,
            creds = if name == "c" { r#""//auth:t""# } else { "" },
            scratch = if scratch { r#""//s:s""# } else { "" },
            order = order.display(),
        )
    };
    ws.write_build_file(
        "app",
        &(format!(
            r#"target(name = "hold", driver = "bash", out = "o.txt", cache = False,
       resources = {{"gate": 1}},
       run = ["touch '{started}'; {wait}; printf held > o.txt"])
"#,
            started = started.display(),
            wait = g.script("true"),
        ) + &ran("c")
            + &ran("x")),
    );
    let run = |addr: &'static str| {
        let ws = Arc::clone(&ws);
        tokio::spawn(async move { ws.run(addr).await.map(drop) })
    };
    let c_outcome = tokio::time::timeout(NESTED_DEADLINE, async {
        let hold = run("//app:hold");
        until(|| started.exists()).await;
        let c = run("//app:c");
        until(|| queued(&ws) == 1).await;
        anyhow::ensure!(acquisitions(&counter) == 1, "c queued holding its material");
        let x = run("//app:x");
        if !scratch {
            until(|| queued(&ws) == 2).await;
        }
        wait_past_expiry(&expiry).await?;
        g.open()?;
        hold.await??;
        let c = c.await?;
        x.await??;
        anyhow::Ok(c)
    })
    .await
    .with_context(|| format!("hung: {:?}", ws.engine.resource_snapshot()))??;
    let order = std::fs::read_to_string(&order)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    Ok((order, acquisitions(&counter), c_outcome))
}

/// [`lapsing_once_credential`] whose second run fails: the refresh's error
/// is the source's, not a `RefreshCannot`.
fn lapsing_then_failing_credential(counter: &std::path::Path, expiry: &std::path::Path) -> String {
    format!(
        r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{c}'; n=$(($(wc -l < '{c}'))); if [ \"$n\" = 1 ]; then e=$(($(date +%s)+3)); echo $e > '{e}'; printf '{{\"token\":\"v%s\",\"expires\":\"%s\"}}' \"$n\" \"$e\"; else exit 3; fi"],
           fields = {{"token": "token"}}, expires = "expires")],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
        c = counter.display(),
        e = expiry.display(),
    )
}

/// [`lapsing_once_producer`] whose producer declares the scratch slot `//s:s`.
fn lapsing_once_producer_on_scratch(counter: &std::path::Path, expiry: &std::path::Path) -> String {
    lapsing_once_producer(counter, expiry).replacen(
        "cache = False,",
        r#"cache = False, scratch = ["//s:s"],"#,
        1,
    )
}

/// When the command of an in-place refresh fails (which is not `RefreshCannot`),
/// the run fails. The command is not run a third time, and `//app:c`'s own command
/// never runs. `//app:x`, behind it, still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_in_place_refresh_fails_the_run_without_a_third_command() -> anyhow::Result<()> {
    let (order, runs, c) =
        lapsed_once_admitted_with(lapsing_then_failing_credential, false).await?;
    let err = expect_err(c, "a failing refresh must fail the run");
    anyhow::ensure!(!is_cancelled(&err), "a failure, not a cancellation");
    anyhow::ensure!(
        hcore::hmemoizer::find::<heph::engine::credential::RefreshCannot>(&err).is_none(),
        "the source's own failure, not RefreshCannot"
    );
    anyhow::ensure!(runs == 2, "the first fetch and one refresh, got {runs}");
    anyhow::ensure!(order == ["x"], "c never ran its command: {order:?}");
    Ok(())
}

/// `//app:c` declares scratch `//s:s` and a credential from a command, which has
/// lapsed once it is admitted. The refresh runs in place and keeps the scratch
/// slot, so `//app:x`, which waits on that slot, runs after it.
///
/// The engine does not count the grants of a scratch slot, so the test checks the
/// order. If the refresh released the slot, `//app:x` would get it, and then the
/// `gate` pool, and would run first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lapse_after_scratch_is_held_refreshes_keeping_the_slot() -> anyhow::Result<()> {
    let (order, runs, c) = lapsed_once_admitted_with(lapsing_once_credential, true).await?;
    c?;
    anyhow::ensure!(order == ["c", "x"], "c kept its scratch slot: {order:?}");
    anyhow::ensure!(runs == 2, "one in-place refresh, got {runs}");
    Ok(())
}

/// The same, but the source of the credential is a producer that declares the same
/// scratch slot. The refresh is `RefreshCannot`, so `//app:c` gives back the slot
/// and its admission, and the producer builds with the slot. Otherwise the run
/// would wait on its own slot and never finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lapse_after_scratch_is_held_hands_the_slot_to_the_producer() -> anyhow::Result<()> {
    let (order, runs, c) =
        lapsed_once_admitted_with(lapsing_once_producer_on_scratch, true).await?;
    c?;
    anyhow::ensure!(runs == 2, "one more run of the producer, got {runs}");
    anyhow::ensure!(order.len() == 2, "both ran: {order:?}");
    Ok(())
}

/// Once the run is admitted, an `exec` source runs again in place. `//app:c` keeps
/// its admission while the source's command runs again, so `//app:x`, queued behind
/// it, still runs after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lapse_found_once_admitted_refreshes_in_place_and_keeps_its_place() -> anyhow::Result<()>
{
    let (order, runs) = lapsed_once_admitted(lapsing_once_credential).await?;
    anyhow::ensure!(order == ["c", "x"], "c kept its admission: {order:?}");
    anyhow::ensure!(runs == 2, "one more run of the source, got {runs}");
    Ok(())
}

/// A producer source cannot run again in place (`RefreshCannot`). `//app:c` gives
/// back its admission, `//app:x` takes it, and `//app:c` acquires its credential
/// again behind it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lapse_that_cannot_refresh_in_place_hands_the_admission_back() -> anyhow::Result<()> {
    let (order, runs) = lapsed_once_admitted(lapsing_once_producer).await?;
    anyhow::ensure!(
        order == ["x", "c"],
        "c handed its admission to x: {order:?}"
    );
    anyhow::ensure!(runs == 2, "one more run of the producer, got {runs}");
    Ok(())
}

/// Two credentials from commands: `n`, which lives `ttl` and whose token is
/// `s<run>`, and `c`, whose command is given `n` and returns `n`'s token as its own.
fn nested_counting(n_runs: &std::path::Path, c_runs: &std::path::Path, ttl: &str) -> String {
    format!(
        r#"
target(name = "n", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{n}'; k=$(($(wc -l < '{n}'))); printf '{{\"token\":\"s%s\"}}' \"$k\""],
           fields = {{"token": "token"}})],
       ttl = "{ttl}", present = {{"env": {{"N": "${{token}}"}}}})
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{c}'; printf '{{\"token\":\"%s\"}}' \"$N\""],
           fields = {{"token": "token"}}, credentials = ["//auth:n"])],
       ttl = "10m", present = {{"env": {{"C": "${{token}}"}}}})
"#,
        n = n_runs.display(),
        c = c_runs.display(),
    )
}

/// The first fetch of credential `c` holds credential `n`, which lapses while `c`'s
/// flight waits for `c`'s cross-process lock. Here a second lock on the same
/// directory holds it until `n` has lapsed. Once it has the lock, the flight finds
/// `n` lapsed and ends `InputsLapsed`. The fetch then starts again and fetches `n`
/// again, and `c`'s command runs once, with the fresh `n`.
///
/// Credential code reads the engine's wall clock. The test moves that clock past
/// `n`'s ttl while the flight waits. So no real time passes, and the fresh `n`
/// cannot lapse before `c`'s command reads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_nested_credential_that_lapses_while_the_flight_waits_is_fetched_again()
-> anyhow::Result<()> {
    use heph::engine::credential::{Chain, CredentialLock};
    use heph::engine::credential_flight::Phase;
    let ws = sandbox_pool_ws(8)?;
    let (n_runs, c_runs) = (ws.dir.path().join("n"), ws.dir.path().join("c"));
    ws.write_build_file("auth", &nested_counting(&n_runs, &c_runs, "10m"));
    let (c, n) = (addr("//auth:c"), addr("//auth:n"));
    deadline(&ws, async {
        // `n` under the root chain is the one that `c`'s source holds.
        let inner = ws
            .engine
            .acquire_credential(&ws.engine.new_state(), &n, &Chain::root())
            .await?;
        let c_key = first_source_key_on(&ws, "//auth:c", std::slice::from_ref(&inner.key)).await?;
        let lock = CredentialLock::new(
            heph::engine::LockBackend::Fs,
            ws.engine.home.join("lock").join("auth"),
        );
        let held = lock.write(&c_key).await?;
        let fetch = spawn_acquired(&ws, &c);
        until(|| ws.engine.credential_phase_for_test(&c) == Some(Phase::AwaitingOtherProcess))
            .await;
        anyhow::ensure!(
            acquisitions(&n_runs) == 1,
            "C's flight holds the first N while it waits"
        );
        ws.engine
            .advance_wall_clock(std::time::Duration::from_secs(11 * 60));
        drop(held);

        let got = fetch.await??;
        anyhow::ensure!(
            got.material.fields.get("token").map(String::as_str) == Some("s2"),
            "C's command saw the fresh N, got {:?}",
            got.material.fields.get("token")
        );
        anyhow::ensure!(
            (acquisitions(&n_runs), acquisitions(&c_runs)) == (2, 1),
            "N fetched again, C run once, got {:?}",
            (acquisitions(&n_runs), acquisitions(&c_runs))
        );
        anyhow::ensure!(ws.engine.credential_flights_for_test() == 0);
        Ok(())
    })
    .await
}

/// [`first_source_key`] for a workspace built by [`pools_ws`].
async fn first_source_key_on(
    ws: &htestkit::Workspace,
    addr: &str,
    parents: &[String],
) -> anyhow::Result<String> {
    let spec = ws.get_spec(addr).await?;
    let def = hbuiltins::plugincredential::parse_declaration(&spec)?;
    let source = def.sources.first().context("a declaration with a source")?;
    let mut config = serde_json::to_string(source)?;
    let env = source.own_env(ws.dir.path())?;
    if !env.is_empty() {
        config.push('\n');
        config.push_str(&serde_json::to_string(&env)?);
    }
    Ok(heph::engine::credential_store::resolution_key(
        addr, &config, parents,
    ))
}

/// `cred`'s acquisition on a new state of `ws`'s engine, from the root
/// chain, as its own task, keeping what it acquired.
fn spawn_acquired(
    ws: &htestkit::Workspace,
    cred: &heph::htaddr::Addr,
) -> tokio::task::JoinHandle<anyhow::Result<heph::engine::credential::Acquired>> {
    let (engine, cred) = (Arc::clone(&ws.engine), cred.clone());
    tokio::spawn(async move {
        engine
            .acquire_credential(
                &engine.new_state(),
                &cred,
                &heph::engine::credential::Chain::root(),
            )
            .await
    })
}

/// The command of one credential needs a second credential, whose command needs the
/// first. The loop is refused before any flight, the error names the whole loop,
/// and neither command runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_loop_through_a_presented_credential_fails_before_any_flight() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    let (c_runs, n_runs) = (ws.dir.path().join("c"), ws.dir.path().join("n"));
    ws.write_build_file(
        "auth",
        &(counted_exec("c", &c_runs, "c", "10m", r#""//auth:n""#, "C")
            + &counted_exec("n", &n_runs, "n", "10m", r#""//auth:c""#, "N")),
    );
    ws.write_build_file("app", &consumer("u", r#""//auth:c""#, ""));
    let (c, n) = (addr("//auth:c"), addr("//auth:n"));
    deadline(&ws, async {
        expect_err(ws.run("//app:u").await, "a consumer of a loop must fail");
        // The consumer's failure holds only the rendered loop. The error of the
        // acquisition itself holds it typed.
        let err = expect_err(
            spawn_acquire(&ws, &ws.engine.new_state(), "//auth:c").await?,
            "a loop must fail",
        );
        let lp = hcore::hmemoizer::find::<heph::engine::credential::CredentialLoop>(&err)
            .context("a typed CredentialLoop")?;
        anyhow::ensure!(
            lp.path == [c.clone(), n.clone(), c.clone()],
            "{:?}",
            lp.path
        );
        anyhow::ensure!(
            (acquisitions(&c_runs), acquisitions(&n_runs)) == (0, 0),
            "neither command ran"
        );
        anyhow::ensure!(ws.engine.credential_flights_for_test() == 0);
        Ok(())
    })
    .await
}

/// The probe of a source that a plugin provides can name a runner
/// (`resolves("sh", Some(runner))`). The walk prepares the runner on the
/// credential's own edges, and the command then runs under it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_runner_named_by_a_components_probe_is_prepared_in_b() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    ws.write_build_file("r", &wrap_runner("r", ""));
    ws.write_build_file(
        "auth",
        r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"token\":\"under-r\"}'"],
                                 runner = "//r:r", fields = {"token": "token"})],
       present = {"env": {"T": "${token}"}})"#,
    );
    let (c, r) = (addr("//auth:c"), addr("//r:r"));
    deadline(&ws, async {
        let rs = ws.engine.new_state();
        let got = ws
            .engine
            .acquire_credential(&rs, &c, &heph::engine::credential::Chain::root())
            .await?;
        anyhow::ensure!(rs.has_edge_for_test(&c, &r), "R was prepared on C's edges");
        anyhow::ensure!(
            got.material.fields.get("token").map(String::as_str) == Some("under-r"),
            "the command ran under R"
        );
        Ok(())
    })
    .await
}

/// Two engines on one home fetch the same credential at once. The second waits on
/// the first's cross-process lock and then finds the stored entry, so the command
/// runs once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_engines_one_home_run_the_command_once() -> anyhow::Result<()> {
    use heph::engine::credential_flight::Phase;
    let ws = Workspace::new();
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    ws.write_build_file("auth", &exec_cred("c", &g.script(PRINT_TOKEN)));
    let other = ws.reopen()?;
    let c = addr("//auth:c");
    let acquire = |engine: &Arc<heph::engine::Engine>| {
        let (engine, c) = (Arc::clone(engine), c.clone());
        tokio::spawn(async move {
            engine
                .acquire_credential(
                    &engine.new_state(),
                    &c,
                    &heph::engine::credential::Chain::root(),
                )
                .await
        })
    };
    deadline(&ws, async {
        let first = acquire(&ws.engine);
        until(|| g.runs() == 1).await;
        let second = acquire(&other);
        until(|| other.credential_phase_for_test(&c) == Some(Phase::AwaitingOtherProcess)).await;
        g.open()?;
        let (a, b) = (first.await??, second.await??);
        anyhow::ensure!(g.runs() == 1, "one command run, got {}", g.runs());
        anyhow::ensure!(a.material.fields == b.material.fields);
        anyhow::ensure!(ws.engine.credential_flights_for_test() == 0);
        anyhow::ensure!(other.credential_flights_for_test() == 0);
        Ok(())
    })
    .await
}

/// A first fetch waits for another process's credential lock with no time limit. The
/// limit that the second engine has for this lock when material has lapsed, `W`, is
/// 500ms, and the first engine's command holds the lock for `2 × W`. The second
/// engine's fetch stays in `AwaitingOtherProcess` for that time, and ends with the
/// material, not with a busy error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_first_fetch_waits_for_another_processs_login_with_no_bound() -> anyhow::Result<()> {
    use heph::engine::credential_flight::Phase;
    const W: std::time::Duration = std::time::Duration::from_millis(500);
    let ws = Workspace::new();
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    ws.write_build_file("auth", &exec_cred("c", &g.script(PRINT_TOKEN)));
    let other = ws.reopen()?;
    other.set_lapse_lock_wait_for_test(W);
    let c = addr("//auth:c");
    let acquire = |engine: &Arc<heph::engine::Engine>| {
        let (engine, c) = (Arc::clone(engine), c.clone());
        tokio::spawn(async move {
            engine
                .acquire_credential(
                    &engine.new_state(),
                    &c,
                    &heph::engine::credential::Chain::root(),
                )
                .await
        })
    };
    deadline(&ws, async {
        let holder = acquire(&ws.engine);
        until(|| g.runs() == 1).await;
        let first_fetch = acquire(&other);
        until(|| other.credential_phase_for_test(&c) == Some(Phase::AwaitingOtherProcess)).await;
        // Longer than the limit, so a wait with a limit would have ended.
        tokio::time::sleep(2 * W).await;
        anyhow::ensure!(
            other.credential_phase_for_test(&c) == Some(Phase::AwaitingOtherProcess),
            "the first fetch still waits on the lock"
        );
        g.open()?;
        let (a, b) = (holder.await??, first_fetch.await??);
        anyhow::ensure!(a.material.fields == b.material.fields, "material, not busy");
        anyhow::ensure!(g.runs() == 1, "one command run, got {}", g.runs());
        anyhow::ensure!(other.credential_flights_for_test() == 0);
        Ok(())
    })
    .await
}

/// A producer credential `//auth:c` from `//auth:p`, which runs `script` and then
/// writes a token long enough to be scrubbed. Two consumers print the token into
/// their log and fail, so the log is kept.
fn cross_request_producer(ws: &htestkit::Workspace, script: &str) {
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "p", driver = "bash", cache = False, out = {{"credential": "cred.json"}},
       run = ["{script}; printf '{{\"token\":\"cross-request-secret\",\"expires_in\":600}}' > cred.json"])
target(name = "c", driver = "auth.credential", sources = ["//auth:p"],
       present = {{"env": {{"T": "${{token}}"}}}})
"#
        ),
    );
    let echo = |name: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", out = [], cache = False,
       credentials = ["//auth:c"], run = ["echo \"{name} using $T\"", "exit 3"])
"#
        )
    };
    ws.write_build_file("app", &(echo("u1") + &echo("u2")));
}

/// The failure-slot `log.txt` bodies under `ws`'s home that contain `marker`.
fn failure_logs_with(ws: &htestkit::Workspace, marker: &str) -> Vec<String> {
    walkdir(&ws.engine.home.join("failures"))
        .into_iter()
        .filter(|p| p.file_name().is_some_and(|n| n == "log.txt"))
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .filter(|b| b.contains(marker))
        .collect()
}

/// The consumer of a second request joins the producer flight of the first. The
/// second request scrubs its own run: the token that `u2` prints is redacted in
/// `u2`'s log.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cross_request_joiner_scrubs_its_own_run() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    cross_request_producer(&ws, &g.script("true"));
    let c = addr("//auth:c");
    deadline(&ws, async {
        let r1 = spawn_result(&ws, &ws.engine.new_state(), "//app:u1");
        until(|| g.runs() == 1).await;
        let r2 = spawn_result(&ws, &ws.engine.new_state(), "//app:u2");
        until(|| ws.engine.credential_waiters_for_test(&c) == 2).await;
        g.open()?;
        for r in [r1, r2] {
            drop(expect_err(r.await?, "the consumer exits 3"));
        }
        anyhow::ensure!(g.runs() == 1, "P ran once, got {}", g.runs());
        let logs = failure_logs_with(&ws, "u2 using");
        anyhow::ensure!(logs.len() == 1, "u2's failure log: {logs:?}");
        anyhow::ensure!(
            !logs[0].contains("cross-request-secret") && logs[0].contains("[redacted]"),
            "the second request scrubbed its own run: {logs:?}"
        );
        Ok(())
    })
    .await
}

/// The producer fails while a second request waits on its flight. Both requests get
/// the failure. A third request runs the producer again and does not reuse the
/// failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_producer_failure_reaches_both_requests_and_is_not_kept() -> anyhow::Result<()> {
    let ws = sandbox_pool_ws(8)?;
    let g = Gates::new()?;
    let _open = g.open_on_drop();
    cross_request_producer(&ws, &g.script("exit 4"));
    let c = addr("//auth:c");
    deadline(&ws, async {
        let r1 = spawn_result(&ws, &ws.engine.new_state(), "//app:u1");
        until(|| g.runs() == 1).await;
        let r2 = spawn_result(&ws, &ws.engine.new_state(), "//app:u2");
        until(|| ws.engine.credential_waiters_for_test(&c) == 2).await;
        g.open()?;
        for r in [r1, r2] {
            let err = expect_err(r.await?, "the producer's failure reaches the consumer");
            anyhow::ensure!(!is_cancelled(&err), "a failure, not a cancellation");
            // The failure of a producer is never marked to be remembered.
            anyhow::ensure!(
                hcore::hmemoizer::find::<heph::engine::credential::AcquireFailed>(&err)
                    .is_none_or(|f| !f.remember),
                "a producer's failure is not remembered: {err:#}"
            );
        }
        anyhow::ensure!(
            failure_logs_with(&ws, "using").is_empty(),
            "neither consumer ran its command"
        );
        anyhow::ensure!(g.runs() == 1, "P ran once for both, got {}", g.runs());
        drop(expect_err(
            spawn_result(&ws, &ws.engine.new_state(), "//app:u1").await?,
            "P fails again",
        ));
        anyhow::ensure!(
            g.runs() == 2,
            "a third request runs P again, got {}",
            g.runs()
        );
        anyhow::ensure!(ws.engine.credential_flights_for_test() == 0);
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------
// A cache credential in CI
// ---------------------------------------------------------------------------

/// What one run of [`ci_cache_run`] did.
struct CiRun {
    /// Builds of the `exec` source's tool.
    built: usize,
    /// Runs of the `exec` source's CLI.
    ran: usize,
    /// The `Authorization` header of each request the cache server saw.
    seen: Vec<Option<String>>,
    state: Option<heph::engine::cache_credential::CacheCredentialState>,
    /// The phase of each `RemoteCacheDisabled` the run emitted.
    disabled: Vec<&'static str>,
}

/// The `Authorization` header of each request, in arrival order.
type SeenAuth = Arc<std::sync::Mutex<Vec<Option<String>>>>;

/// An HTTP cache that holds nothing: every request is answered 404, after its
/// `Authorization` header is recorded.
fn empty_cache_server() -> anyhow::Result<(u16, SeenAuth)> {
    use std::io::{BufRead as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let seen = SeenAuth::default();
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = std::io::BufReader::new(&stream);
            let mut auth = None;
            let mut line = String::new();
            // The headers end at the empty line ("\r\n").
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("authorization")
                {
                    auth = Some(value.trim().to_owned());
                }
                line.clear();
            }
            record.lock().expect("seen").push(auth);
            drop((&stream).write_all(
                b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            ));
        }
    });
    Ok((port, seen))
}

/// Run one cacheable target that is not in the local cache, on an engine whose `ci`
/// cache names `//auth:cache`. The credential's chain is `first`, then an `exec`
/// source whose CLI `//tools:cli` builds, as for a developer's sign-in on a laptop.
async fn ci_cache_run(first: &str) -> anyhow::Result<CiRun> {
    let (port, seen) = empty_cache_server()?;
    let ws = Workspace::with_remote_caches(vec![heph::engine::RemoteCacheDef {
        name: "ci".to_owned(),
        uri: format!("http://127.0.0.1:{port}/cache"),
        read: true,
        write: true,
        concurrency: 4,
        endpoint: None,
        region: None,
        credential: Some(heph::htaddr::parse_addr("//auth:cache")?),
    }]);
    let built = ws.dir.path().join("tool-built");
    let ran = ws.dir.path().join("cli-ran");
    ws.write_file(
        "tools/cli.sh",
        &format!(
            "#!/bin/sh\necho x >> '{}'\nprintf '{{\"token\":\"cli-token\"}}'\n",
            ran.display()
        ),
    );
    ws.write_build_file(
        "tools",
        &format!(
            r#"target(name = "cli", driver = "bash", out = "heph-e2e-ci-cli",
       deps = {{"s": "//@heph/fs:file@f=tools/cli.sh"}},
       run = "echo x >> {}; cp $SRC_S $OUT && chmod +x $OUT")
"#,
            built.display()
        ),
    );
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "cache", driver = "auth.credential",
       sources = [{first},
                  heph.auth.exec(["heph-e2e-ci-cli"], fields = {{"token": "token"}},
                                 tools = ["//tools:cli"])],
       present = {{"env": {{"T": "${{token}}"}}}})
"#
        ),
    );
    ws.write_build_file(
        "pkg",
        r#"target(name = "a", driver = "bash", out = "o.txt", run = "echo a > $OUT")"#,
    );

    let pkg = heph::htmatcher::Matcher::Package(heph::htpkg::PkgBuf::from("pkg"));
    let (res, events) = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        common::run_drain_events(&ws.engine, &pkg),
    )
    .await
    .context("the run hung")?;
    res?;
    let lines = |p: &std::path::Path| std::fs::read_to_string(p).map_or(0, |s| s.lines().count());
    let disabled = events
        .iter()
        .filter_map(|e| match &e.kind {
            heph::engine::event::BuildEventKind::RemoteCacheDisabled { phase, .. } => {
                Some(phase.as_str())
            }
            _ => None,
        })
        .collect();
    let seen = seen.lock().expect("seen").clone();
    Ok(CiRun {
        built: lines(&built),
        ran: lines(&ran),
        seen,
        state: ws.engine.remote_caches().credential_state("ci"),
        disabled,
    })
}

/// In CI the source that wins for a cache credential is `oidc` or `env`, which are
/// both builtin. So its first fetch builds no tool and runs no CLI, although the
/// chain's `exec` source (the sign-in on a laptop) names a tool that would have to
/// be built.
///
/// - With `oidc`, the fetch spawns nothing, and then the cache turns off, because
///   an `id_token` is not a bearer that an `http` cache accepts.
/// - With `env`, the cache works: `env(["TOKEN"])` yields the field `token`, the
///   cache's bearer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ci_bootstrap_with_oidc_builds_no_tool() -> anyhow::Result<()> {
    use heph::engine::cache_credential::CacheCredentialState;
    let _oidc = GENERIC_OIDC.lock().await;
    let _id_token = EnvVar::set("HEPH_OIDC_TOKEN", "ci-id-token");
    let _token = EnvVar::set("TOKEN", "ci-cache-token");

    let oidc =
        ci_cache_run(r#"heph.auth.oidc("auth.generic", present = {"env": {"T": "${id_token}"}})"#)
            .await?;
    assert_eq!((oidc.built, oidc.ran), (0, 0), "oidc won: nothing spawned");
    assert!(
        matches!(&oidc.state, Some(CacheCredentialState::Disabled { phase, .. })
            if phase.as_str() == "kind"),
        "{:?}",
        oidc.state
    );
    assert_eq!(oidc.disabled, ["kind"]);
    assert!(oidc.seen.is_empty(), "never contacted: {:?}", oidc.seen);

    let env = ci_cache_run(r#"heph.auth.env(["TOKEN"])"#).await?;
    assert_eq!((env.built, env.ran), (0, 0), "env won: nothing spawned");
    assert_eq!(env.state, Some(CacheCredentialState::Enabled));
    assert!(env.disabled.is_empty(), "{:?}", env.disabled);
    assert!(!env.seen.is_empty(), "the cache was read");
    for auth in &env.seen {
        assert_eq!(auth.as_deref(), Some("Bearer ci-cache-token"));
    }
    Ok(())
}

/// `addr`'s material, acquired by name in a request of its own on `engine`.
async fn acquire_on(
    engine: &Arc<heph::engine::Engine>,
    addr: &str,
) -> anyhow::Result<heph::engine::credential::Acquired> {
    let addr = heph::htaddr::parse_addr(addr)?;
    engine
        .acquire_credential(
            &engine.new_state(),
            &addr,
            &heph::engine::credential::Chain::root(),
        )
        .await
}

/// `acquired`'s field `name`, or empty.
fn field_of(acquired: &heph::engine::credential::Acquired, name: &str) -> String {
    acquired
        .material
        .fields
        .get(name)
        .cloned()
        .unwrap_or_default()
}

/// A credential delegates to one whose material comes from the job's environment.
/// The key of the delegate holds a digest of that material, and the key of the
/// delegating credential holds the delegate's key. The material is never written
/// to disk. So the next job on a reused machine (a shared runner home) gets its own
/// identity, not the last job's.
#[tokio::test]
async fn a_delegation_to_environment_material_follows_the_next_jobs_identity() -> anyhow::Result<()>
{
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "job", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_R5_DELEGATE"])], ttl = "10m",
       present = {"env": {"JOB": "${heph_e2e_r5_delegate}"}})
target(name = "alias", driver = "auth.credential", sources = ["//auth:job"],
       present = {"env": {"ALIAS": "${heph_e2e_r5_delegate}"}})
"#,
    );
    let first = {
        let _job = EnvVar::set("HEPH_E2E_R5_DELEGATE", "r5-delegate-job-1");
        let got = acquire_on(&ws.engine, "//auth:alias").await?;
        assert_eq!(field_of(&got, "heph_e2e_r5_delegate"), "r5-delegate-job-1");
        assert!(
            got.env_derived,
            "a delegation to env material is env-derived"
        );
        got
    };
    let _job = EnvVar::set("HEPH_E2E_R5_DELEGATE", "r5-delegate-job-2");
    let next = ws.reopen()?;
    let got = acquire_on(&next, "//auth:alias").await?;
    assert_eq!(
        field_of(&got, "heph_e2e_r5_delegate"),
        "r5-delegate-job-2",
        "the second job is handed its own identity"
    );
    assert_ne!(got.key, first.key, "each job's identity keys apart");
    for f in walkdir(&ws.engine.home.join("auth")) {
        let body = String::from_utf8_lossy(&std::fs::read(&f).unwrap_or_default()).into_owned();
        assert!(
            !body.contains("r5-delegate-job-1") && !body.contains("r5-delegate-job-2"),
            "a job's material is at rest in {}",
            f.display()
        );
    }
    Ok(())
}

/// The same through a producer: `mint` (`cache = False`) names a credential read
/// from the job's environment and mints its material from it. Its key holds that
/// credential's key (`producer-credential:<addr>:<key>:…`), which holds a digest of
/// the material. What `mint` makes is derived from the environment too, so it is
/// never written. The next job on a reused machine runs the producer again with its
/// own identity, and does not get what the last job minted.
#[tokio::test]
async fn a_producer_of_environment_material_follows_the_next_jobs_identity() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "job", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_R5_PRODUCER"])], ttl = "10m",
       present = {"env": {"JOB": "${heph_e2e_r5_producer}"}})
target(name = "mint", driver = "bash", cache = False, credentials = ["//auth:job"],
       out = {"credential": "cred.json"},
       run = ["printf '{\"token\":\"kc-%s\",\"expires_in\":3600}' \"$JOB\" > cred.json"])
target(name = "kc", driver = "auth.credential", sources = ["//auth:mint"],
       present = {"env": {"KC": "${token}"}})
"#,
    );
    let first = {
        let _job = EnvVar::set("HEPH_E2E_R5_PRODUCER", "r5-producer-job-1");
        let got = acquire_on(&ws.engine, "//auth:kc").await?;
        assert_eq!(field_of(&got, "token"), "kc-r5-producer-job-1");
        got
    };
    let _job = EnvVar::set("HEPH_E2E_R5_PRODUCER", "r5-producer-job-2");
    let next = ws.reopen()?;
    let got = acquire_on(&next, "//auth:kc").await?;
    assert_eq!(
        field_of(&got, "token"),
        "kc-r5-producer-job-2",
        "the producer runs again under the second job's identity"
    );
    assert!(
        first.env_derived && got.env_derived,
        "a producer that used env material is env-derived"
    );
    assert_ne!(got.key, first.key, "each job's identity keys apart");
    for f in walkdir(&ws.engine.home.join("auth")) {
        let body = String::from_utf8_lossy(&std::fs::read(&f).unwrap_or_default()).into_owned();
        assert!(
            !body.contains("kc-r5-producer-job-1") && !body.contains("kc-r5-producer-job-2"),
            "a job's minted material is at rest in {}",
            f.display()
        );
    }
    Ok(())
}

/// The same through the producer's dependency closure: `mint` names no credential,
/// but embeds what its uncached dep `tok` wrote with a credential read from the
/// job's environment. The key of `mint`'s material holds that credential too.
#[tokio::test]
async fn a_producer_whose_dep_used_environment_material_follows_the_next_jobs_identity()
-> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "job", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_R5_PRODUCER_DEP"])], ttl = "10m",
       present = {"env": {"JOB": "${heph_e2e_r5_producer_dep}"}})
target(name = "tok", driver = "bash", cache = False, credentials = ["//auth:job"],
       out = "tok.txt", run = ["printf '%s' \"$JOB\" > tok.txt"])
target(name = "mint", driver = "bash", cache = False, deps = {"tok": ["//auth:tok"]},
       out = {"credential": "cred.json"},
       run = ["printf '{\"token\":\"kc-%s\",\"expires_in\":3600}' \"$(cat $SRC_TOK)\" > cred.json"])
target(name = "kc", driver = "auth.credential", sources = ["//auth:mint"],
       present = {"env": {"KC": "${token}"}})
"#,
    );
    let first = {
        let _job = EnvVar::set("HEPH_E2E_R5_PRODUCER_DEP", "r5-dep-job-1");
        let got = acquire_on(&ws.engine, "//auth:kc").await?;
        assert_eq!(field_of(&got, "token"), "kc-r5-dep-job-1");
        got
    };
    let _job = EnvVar::set("HEPH_E2E_R5_PRODUCER_DEP", "r5-dep-job-2");
    let next = ws.reopen()?;
    assert_eq!(
        field_of(&acquire_on(&next, "//auth:kc").await?, "token"),
        "kc-r5-dep-job-2",
        "the producer runs again under the second job's identity"
    );
    assert!(first.env_derived, "what its dep used was env material");
    Ok(())
}

// ---------------------------------------------------------------------------
// The environment variables of a cache backend
// ---------------------------------------------------------------------------

/// An engine over `root` with one cache, `uri` at `endpoint`, and with the `aws`
/// plugin's backends when `aws` is true. It finishes the setup of its caches, as a
/// command does when it starts. The cache is read-only because it names no
/// credential, and a plugin cache that writes needs one.
fn engine_with_cache(
    root: &std::path::Path,
    uri: String,
    endpoint: Option<String>,
    aws: bool,
) -> anyhow::Result<Arc<heph::engine::Engine>> {
    let mut engine = heph::engine::Engine::new(heph::engine::Config {
        remote_caches: vec![heph::engine::RemoteCacheDef {
            name: "shared".to_owned(),
            uri,
            read: true,
            write: false,
            concurrency: 4,
            endpoint,
            region: None,
            credential: None,
        }],
        remote_cache_allow_http: true,
        ..heph::engine::Config::for_tests(root)
    })?;
    let at = root.to_path_buf();
    engine.register_provider(move |init| common::buildfile_provider(at, init))?;
    engine.register_managed_driver(|_| {
        Box::new(heph::pluginexec::Driver::new_bash().with_host_path())
    })?;
    if aws {
        engine.register_plugin(hplugin_aws::PLUGIN, |_| {
            Ok(heph::engine::PluginParts::default()
                .with_cache_backends(hplugin_aws::cache_backends()))
        })?;
    }
    engine.finish_remote_caches(heph::engine::MissingBackend::Fail)?;
    Ok(Arc::new(engine))
}

/// The `HEPH_S3_*` variables belong to the `aws` plugin. Its backend reads them from
/// the environment that the host gives it, and nothing in core reads them.
///
/// - With the plugin, an `s3://` cache that names no credential is refused on its
///   first use when the variables hold a key, because only `credential:` signs.
/// - With the plugin and no key, the cache reads the location settings from the
///   variables and sends unsigned requests.
/// - Without the plugin, an `s3://` cache is refused at start.
/// - The `http://` cache of core never signs with these variables.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn env_namespaces_are_read_by_the_plugin_not_core() -> anyhow::Result<()> {
    let _region = EnvVar::set("HEPH_S3_REGION", "us-east-1");
    let root = tempfile::tempdir()?;
    std::fs::create_dir_all(root.path().join("pkg"))?;
    std::fs::write(
        root.path().join("pkg").join("BUILD"),
        r#"target(name = "t", driver = "bash", run = "echo t > $OUT", out = "out.txt")"#,
    )?;
    let local_cache = heph::engine::HomeDir::for_tests(root.path()).join("cache");

    // The plugin reads the variables: with a key in them, a cache with no
    // credential is refused before any request is sent.
    {
        let _key = EnvVar::set("HEPH_S3_ACCESS_KEY_ID", "AKIDHEPHNAMESPACE");
        let _secret = EnvVar::set("HEPH_S3_SECRET_ACCESS_KEY", "namespaced-secret");
        let (port, seen) = empty_cache_server()?;
        let engine = engine_with_cache(
            root.path(),
            "s3://bucket/heph".to_owned(),
            Some(format!("http://127.0.0.1:{port}")),
            true,
        )?;
        common::run_drain(&engine, "//pkg:t").await;
        drop(engine);
        let seen = seen.lock().expect("seen").clone();
        assert!(
            seen.is_empty(),
            "a cache refused for its HEPH_S3_ key still sent requests: {seen:?}"
        );
    }

    // Without the key, the plugin still reads the location settings, and its
    // requests are unsigned.
    std::fs::remove_dir_all(&local_cache)?;
    let (port, seen) = empty_cache_server()?;
    let engine = engine_with_cache(
        root.path(),
        "s3://bucket/heph".to_owned(),
        Some(format!("http://127.0.0.1:{port}")),
        true,
    )?;
    common::run_drain(&engine, "//pkg:t").await;
    drop(engine);
    let seen = seen.lock().expect("seen").clone();
    assert!(!seen.is_empty(), "the s3 cache was never read");
    assert!(
        seen.iter().all(Option::is_none),
        "a cache with no credential signed: {seen:?}"
    );

    // Core reads none of them: without the plugin, `s3://` is refused.
    let _key = EnvVar::set("HEPH_S3_ACCESS_KEY_ID", "AKIDHEPHNAMESPACE");
    let _secret = EnvVar::set("HEPH_S3_SECRET_ACCESS_KEY", "namespaced-secret");
    let err = engine_with_cache(root.path(), "s3://bucket/heph".to_owned(), None, false)
        .err()
        .context("no plugin provides s3://")?;
    let missing = err
        .chain()
        .find_map(|e| e.downcast_ref::<heph::engine::MissingCacheBackend>())
        .context("typed MissingCacheBackend")?;
    assert_eq!(missing.scheme, "s3");

    // Core's own backend does not sign with them either.
    std::fs::remove_dir_all(&local_cache)?;
    let (port, seen) = empty_cache_server()?;
    let engine = engine_with_cache(
        root.path(),
        format!("http://127.0.0.1:{port}/cache"),
        None,
        false,
    )?;
    common::run_drain(&engine, "//pkg:t").await;
    let seen = seen.lock().expect("seen").clone();
    assert!(!seen.is_empty(), "the http cache was never read");
    assert!(
        seen.iter().all(Option::is_none),
        "core signed with the aws namespace: {seen:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// `pass_env` on an exec source, and an env source's `fields`
// ---------------------------------------------------------------------------

/// A credential `name` whose exec source counts its runs in `counter` and
/// yields the value of the host variable `var` as its command sees it
/// (`unset` when it does not), presented as `CRED_OUT`. `extra` holds more arguments
/// of the `heph.auth.exec` call (`pass_env = [...]`, `env = {...}`). Without the
/// `ttl`, the store would not file what it acquires.
fn echoing_credential(name: &str, counter: &std::path::Path, var: &str, extra: &str) -> String {
    format!(
        r#"target(name = "{name}", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{c}'; printf '{{\"token\":\"%s\"}}' \"${{{var}:-unset}}\""],
           fields = {{"token": "token"}}{extra})],
       ttl = "10m",
       present = {{"env": {{"CRED_OUT": "${{token}}"}}}})
"#,
        c = counter.display()
    )
}

/// A consumer `name` writing what credential `cred` presents as `CRED_OUT`.
fn out_consumer(name: &str, cred: &str) -> String {
    format!(
        r#"target(name = "{name}", driver = "bash", out = "o.txt", cache = False,
       credentials = ["{cred}"], run = ["printf '%s' \"$CRED_OUT\" > o.txt"])
"#
    )
}

/// `addr`'s output, run on a new engine over `ws`'s home, as the next `heph`
/// invocation does. Its process tier starts empty, so a credential that it does not
/// acquire came from the store on disk.
async fn run_fresh(ws: &Workspace, addr: &str) -> anyhow::Result<String> {
    let engine = ws.reopen()?;
    let addr = heph::htaddr::parse_addr(addr)?;
    let res = Arc::clone(&engine)
        .result_addr(
            engine.new_state(),
            &addr,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await?;
    Ok(common::artifact_string(&res))
}

fn runs_in(counter: &std::path::Path) -> usize {
    std::fs::read_to_string(counter)
        .unwrap_or_default()
        .lines()
        .count()
}

/// The command sees a variable that `pass_env` names, as set where heph runs. The
/// same command without `pass_env` does not, because the variable is not among those
/// that heph passes to every acquire command.
#[tokio::test]
async fn pass_env_hands_the_command_the_named_host_variable() -> anyhow::Result<()> {
    let _var = EnvVar::set("HEPH_E2E_PASS_SEES", "profile-a");
    let ws = Workspace::new();
    let (with, without) = (ws.dir.path().join("with"), ws.dir.path().join("without"));
    ws.write_build_file(
        "auth",
        &format!(
            "{}{}",
            echoing_credential(
                "with",
                &with,
                "HEPH_E2E_PASS_SEES",
                r#", pass_env = ["HEPH_E2E_PASS_SEES"]"#
            ),
            echoing_credential("without", &without, "HEPH_E2E_PASS_SEES", ""),
        ),
    );
    ws.write_build_file(
        "app",
        &format!(
            "{}{}",
            out_consumer("with", "//auth:with"),
            out_consumer("without", "//auth:without")
        ),
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:with").await?),
        "profile-a"
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:without").await?),
        "unset",
        "a variable `pass_env` does not name stays off the command"
    );
    Ok(())
}

/// When the source's own `env` and `pass_env` name the same variable, `env` wins:
/// the command gets the value that the author wrote.
#[tokio::test]
async fn explicit_env_beats_pass_env_on_one_name() -> anyhow::Result<()> {
    let _var = EnvVar::set("HEPH_E2E_PASS_WINS", "from-the-host");
    let ws = Workspace::new();
    let counter = ws.dir.path().join("runs");
    ws.write_build_file(
        "auth",
        &echoing_credential(
            "p",
            &counter,
            "HEPH_E2E_PASS_WINS",
            r#", pass_env = ["HEPH_E2E_PASS_WINS"], env = {"HEPH_E2E_PASS_WINS": "declared"}"#,
        ),
    );
    ws.write_build_file("app", &out_consumer("a", "//auth:p"));
    assert_eq!(
        common::artifact_string(&*ws.run("//app:a").await?),
        "declared"
    );
    Ok(())
}

/// The values that `pass_env` passes select the store entry. Material acquired under
/// one value is never served under another. A return to an earlier value reuses its
/// entry, and unset is a value of its own.
#[tokio::test]
async fn pass_env_values_select_the_stored_entry() -> anyhow::Result<()> {
    const VAR: &str = "HEPH_E2E_PASS_KEY";
    let ws = Workspace::new();
    let counter = ws.dir.path().join("runs");
    ws.write_build_file(
        "auth",
        &echoing_credential("p", &counter, VAR, r#", pass_env = ["HEPH_E2E_PASS_KEY"]"#),
    );
    ws.write_build_file("app", &out_consumer("a", "//auth:p"));

    let a = EnvVar::set(VAR, "a");
    assert_eq!(run_fresh(&ws, "//app:a").await?, "a");
    assert_eq!(runs_in(&counter), 1);
    drop(a);

    let b = EnvVar::set(VAR, "b");
    assert_eq!(
        run_fresh(&ws, "//app:a").await?,
        "b",
        "a's entry is not served under b"
    );
    assert_eq!(runs_in(&counter), 2, "b acquires afresh");
    drop(b);

    let a = EnvVar::set(VAR, "a");
    assert_eq!(run_fresh(&ws, "//app:a").await?, "a");
    assert_eq!(
        runs_in(&counter),
        2,
        "back on a, a's stored entry is reused"
    );
    drop(a);

    let unset = EnvVar::unset(VAR);
    assert_eq!(run_fresh(&ws, "//app:a").await?, "unset");
    assert_eq!(runs_in(&counter), 3, "unset is not a's nor b's");
    drop(unset);

    assert_eq!(
        store_keys_of(&ws, "//auth:p")?.len(),
        3,
        "one entry per value: a, b and unset"
    );
    Ok(())
}

/// `heph auth status` and `explain` read the store with `stored_key`. Like the
/// acquisition, it includes what `pass_env` passes from this environment. So it
/// predicts the key under which `a`'s entry is filed, finds the entry, and changes
/// with the value.
#[tokio::test]
async fn stored_key_predicts_the_entry_a_pass_env_value_filed() -> anyhow::Result<()> {
    const VAR: &str = "HEPH_E2E_PASS_PREDICT";
    let ws = Workspace::new();
    let counter = ws.dir.path().join("runs");
    ws.write_build_file(
        "auth",
        &echoing_credential(
            "p",
            &counter,
            VAR,
            r#", pass_env = ["HEPH_E2E_PASS_PREDICT"]"#,
        ),
    );
    ws.write_build_file("app", &out_consumer("a", "//auth:p"));
    let _a = EnvVar::set(VAR, "a");
    run_fresh(&ws, "//app:a").await?;
    let filed = store_keys_of(&ws, "//auth:p")?;
    let [filed] = filed.as_slice() else {
        anyhow::bail!("one entry for //auth:p, got {filed:?}");
    };
    assert_ne!(
        *filed,
        first_source_key(&ws, "//auth:p", &[]).await?,
        "the entry is filed under the pass-env parent, not the bare root key"
    );

    let engine = ws.reopen()?;
    let addr = heph::htaddr::parse_addr("//auth:p")?;
    let spec = ws.get_spec("//auth:p").await?;
    let def = hbuiltins::plugincredential::parse_declaration(&spec)?;
    let source = def.sources.first().context("a declaration with a source")?;
    let rs = engine.new_state();
    assert_eq!(
        engine.stored_key(&rs, &addr, source).await?.as_ref(),
        Some(filed)
    );
    assert!(
        matches!(
            engine.stored_hit(&rs, &addr, source).await?,
            StoreLookup::Hit(_)
        ),
        "status and explain find a's entry"
    );

    let _b = EnvVar::set(VAR, "b");
    assert_ne!(
        engine.stored_key(&rs, &addr, source).await?.as_ref(),
        Some(filed),
        "the prediction moves with the value"
    );
    let found = engine.stored_hit(&rs, &addr, source).await?;
    assert!(matches!(found, StoreLookup::Nothing), "{found:?}");
    Ok(())
}

/// The predicted key is also right for a credential derived from one whose source
/// has `pass_env`. The child's key holds the parent's key, which holds what the
/// parent passes from this environment. So `status` and `explain` find the child's
/// entry under the value it was filed under. Under another value they never report
/// it as the one a run would get.
#[tokio::test]
async fn stored_hit_follows_a_parent_pass_env_value() -> anyhow::Result<()> {
    const VAR: &str = "HEPH_E2E_PASS_PARENT";
    let ws = Workspace::new();
    let counter = ws.dir.path().join("runs");
    let child_runs = ws.dir.path().join("child-runs");
    ws.write_build_file(
        "auth",
        &format!(
            r#"{parent}
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{cc}'; printf '{{\"token\":\"child\"}}'"],
           fields = {{"token": "token"}}, credentials = [":p"])],
       ttl = "10m",
       present = {{"env": {{"CRED_OUT": "${{token}}"}}}})
"#,
            parent = echoing_credential(
                "p",
                &counter,
                VAR,
                r#", pass_env = ["HEPH_E2E_PASS_PARENT"]"#,
            ),
            cc = child_runs.display(),
        ),
    );
    ws.write_build_file("app", &out_consumer("a", "//auth:c"));
    let _a = EnvVar::set(VAR, "a");
    assert_eq!(run_fresh(&ws, "//app:a").await?, "child");
    let filed = store_keys_of(&ws, "//auth:c")?;
    let [filed] = filed.as_slice() else {
        anyhow::bail!("one entry for //auth:c, got {filed:?}");
    };

    let engine = ws.reopen()?;
    let addr = heph::htaddr::parse_addr("//auth:c")?;
    let parent = heph::htaddr::parse_addr("//auth:p")?;
    let spec = ws.get_spec("//auth:c").await?;
    let def = hbuiltins::plugincredential::parse_declaration(&spec)?;
    let source = def.sources.first().context("a declaration with a source")?;
    let rs = engine.new_state();
    assert_eq!(
        engine.stored_key(&rs, &addr, source).await?.as_ref(),
        Some(filed),
        "the child's key folds in the parent's, pass-env parent included"
    );
    let found = engine.stored_hit(&rs, &addr, source).await?;
    assert!(matches!(found, StoreLookup::Hit(_)), "{found:?}");

    let _b = EnvVar::set(VAR, "b");
    assert_ne!(
        engine.stored_key(&rs, &addr, source).await?.as_ref(),
        Some(filed),
        "the parent's value moves the child's key"
    );
    let found = engine.stored_hit(&rs, &addr, source).await?;
    let StoreLookup::DependsOn { parents } = &found else {
        anyhow::bail!("a's entry is not the one a run under b is handed: {found:?}");
    };
    assert_eq!(parents, &[parent]);
    Ok(())
}

/// What `pass_env` passes reaches the key of the credential store and no key of a
/// target: when the value changes, a consumer's def hash and input hash do not.
#[tokio::test]
async fn a_pass_env_value_moves_no_consumer_key() -> anyhow::Result<()> {
    const VAR: &str = "HEPH_E2E_PASS_HASH";
    let ws = Workspace::new();
    let counter = ws.dir.path().join("runs");
    ws.write_build_file(
        "auth",
        &echoing_credential("p", &counter, VAR, r#", pass_env = ["HEPH_E2E_PASS_HASH"]"#),
    );
    ws.write_build_file("app", &out_consumer("a", "//auth:p"));

    let a = EnvVar::set(VAR, "a");
    let engine = ws.reopen()?;
    let (def_a, hashin_a) = (
        def_hash(&engine, "//app:a").await?,
        hashin(&engine, "//app:a").await?,
    );
    drop(a);
    let _b = EnvVar::set(VAR, "b");
    let engine = ws.reopen()?;
    assert_eq!(def_a, def_hash(&engine, "//app:a").await?);
    assert_eq!(hashin_a, hashin(&engine, "//app:a").await?);
    Ok(())
}

/// `heph.auth.env(fields = ...)` maps each material field to the variable that heph
/// reads it from, for variables that are not named after the field. It fills the
/// fields of the declared kind.
#[tokio::test]
async fn env_fields_land_each_variable_in_its_mapped_field() -> anyhow::Result<()> {
    let _login = EnvVar::set("HEPH_E2E_FIELDS_LOGIN", "user-1");
    let _secret = EnvVar::set("HEPH_E2E_FIELDS_SECRET", "secret-1");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "b", driver = "auth.credential",
       sources = [heph.auth.env(fields = {"username": "HEPH_E2E_FIELDS_LOGIN",
                                          "password": "HEPH_E2E_FIELDS_SECRET"},
                                kind = "basic")],
       present = {"env": {"U": "${username}", "P": "${password}"}})"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:b"], run = ["printf '%s:%s' \"$U\" \"$P\" > o.txt"])"#,
    );
    assert_eq!(
        common::artifact_string(&*ws.run("//app:a").await?),
        "user-1:secret-1"
    );
    Ok(())
}

/// If a credential presented to the command sets a variable that `pass_env` also
/// passes, the source is refused. The error names `pass_env` as the other side, and
/// not the source's `env`, which does not mention the variable.
#[tokio::test]
async fn a_presented_variable_colliding_with_pass_env_names_pass_env() -> anyhow::Result<()> {
    let _var = EnvVar::set("HEPH_E2E_PASS_CLASH", "from-the-host");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "inner", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"t\":\"presented\"}'"],
           fields = {"token": "t"})],
       present = {"env": {"HEPH_E2E_PASS_CLASH": "${token}"}})
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"t\":\"x\"}'"],
           fields = {"token": "t"},
           pass_env = ["HEPH_E2E_PASS_CLASH"],
           credentials = ["//auth:inner"])],
       present = {"env": {"CFG": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["true > o.txt"])"#,
    );
    let err = expect_err(ws.run("//app:a").await, "pass_env collides");
    let msg = format!("{err:#}");
    assert!(
        msg.contains(
            "credential //auth:inner presents `HEPH_E2E_PASS_CLASH`, but this source's \
             `pass_env` passes it from the host"
        ),
        "{msg}"
    );
    Ok(())
}

/// The variable that holds the private key. [`GhApp::start`] takes its lock,
/// [`GH_APP`].
const APP_KEY: &str = "HEPH_E2E_GH_APP_KEY";
static GH_APP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A fake GitHub API, and a workspace whose `//auth:app` is
/// `heph.gh.app_token` over it, presented as `present`. The variable of the private
/// key is set for as long as this value lives.
struct GhApp {
    gh: hplugin_gh::app_token::fake::FakeGitHub,
    ws: Workspace,
    _key: EnvVar,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

impl GhApp {
    async fn start(present: &str) -> Self {
        let lock = GH_APP.lock().await;
        let gh = hplugin_gh::app_token::fake::FakeGitHub::start();
        let key = EnvVar::set(APP_KEY, &gh.pem());
        let ws = Workspace::new();
        ws.write_build_file(
            "auth",
            &format!(
                r#"target(name = "app", driver = "auth.credential",
       sources = [heph.gh.app_token(app_id = "{}", private_key_env = "{APP_KEY}", owner = "acme",
                                    repositories = ["private-tool"],
                                    permissions = {{"contents": "read"}}, api_url = "{}")],
       present = {present})"#,
                hplugin_gh::app_token::fake::APP_ID,
                gh.base,
            ),
        );
        // `$GH_TOKEN`, as `heph.gh.present` hands it over.
        ws.write_build_file(
            "app",
            r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:app"], run = ["printf '%s' \"$GH_TOKEN\" > o.txt"])"#,
        );
        Self {
            gh,
            ws,
            _key: key,
            _lock: lock,
        }
    }

    async fn acquire(
        &self,
        engine: &Arc<heph::engine::Engine>,
    ) -> anyhow::Result<heph::engine::credential::Acquired> {
        engine
            .acquire_credential(
                &engine.new_state(),
                &heph::htaddr::parse_addr("//auth:app")?,
                &heph::engine::credential::Chain::root(),
            )
            .await
    }

    /// No file under heph's home holds the key, a JWT or a token.
    fn assert_nothing_on_disk(&self) {
        for f in walkdir(&self.ws.engine.home) {
            let body = std::fs::read(&f).unwrap_or_default();
            let leak = self.gh.leak_in(&String::from_utf8_lossy(&body));
            assert_eq!(leak, None, "{}", f.display());
        }
    }
}

/// An app fetches a private release asset. One minted token, presented as a netrc,
/// authenticates every request of the `release_asset` chain. Nothing of the token is
/// on disk, and the asset's cache key does not hold it: another process with no
/// private key gets the cached asset.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gh_app_token_fetches_a_private_release_asset() -> anyhow::Result<()> {
    use sha2::Digest as _;
    let app = GhApp::start(r#"heph.gh.netrc("127.0.0.1")"#).await;
    let asset = hplugin_gh::app_token::fake::ASSET;
    app.ws.write_build_file(
        "p",
        &format!(
            r#"heph.gh.release_asset(name = "tool", repo = "acme/private-tool", tag = "v1",
    asset = "tool.sh", sha256 = "{}", credentials = ["//auth:app"],
    server_url = "{}", api_url = "{}")"#,
            hex::encode(sha2::Sha256::digest(asset)),
            app.gh.base,
            app.gh.base,
        ),
    );
    let got = common::artifact_string(&*app.ws.run("//p:tool").await?);
    assert_eq!(got.as_bytes(), asset);
    let lines = app.gh.lines();
    assert_eq!(
        lines,
        [
            "GET /orgs/acme/installation",
            "POST /app/installations/42/access_tokens",
            "GET /repos/acme/private-tool/releases/tags/v1",
            "GET /repos/acme/private-tool/releases/assets/7",
        ],
        "one token serves the whole chain"
    );
    app.assert_nothing_on_disk();

    let _unset = EnvVar::unset(APP_KEY);
    common::run_drain(&app.ws.reopen()?, "//p:tool").await;
    assert_eq!(app.gh.lines(), lines, "served from the cache");
    Ok(())
}

/// heph keeps a token until GitHub's `expires_at` is near. Then the next acquire, or
/// the refresh that git's helper calls, mints a new one. Another process mints its
/// own, because no token is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gh_app_token_is_minted_again_once_it_expires() -> anyhow::Result<()> {
    let app = GhApp::start("heph.gh.present()").await;
    let engine = &app.ws.engine;
    let token = |a: &heph::engine::credential::Acquired| a.material.fields["token"].clone();
    let first = app.acquire(engine).await?;
    assert_eq!(token(&app.acquire(engine).await?), token(&first), "held");
    assert_eq!(
        common::artifact_string(&*app.ws.run("//app:a").await?),
        token(&first),
        "presented as $GH_TOKEN"
    );
    assert_eq!(app.gh.tokens().len(), 1);

    // The fake API uses the real clock, and the engine reads this one.
    app.gh.set(|s| s.lifetime = 2 * 3600);
    engine.advance_wall_clock(std::time::Duration::from_secs(61 * 60));
    let second = app.acquire(engine).await?;
    assert_ne!(token(&second), token(&first));
    assert_eq!(app.gh.tokens().len(), 2, "lapsed, so minted once more");

    app.gh.set(|s| s.lifetime = 4 * 3600);
    engine.advance_wall_clock(std::time::Duration::from_secs(61 * 60));
    let live = engine
        .live_credential(
            &engine.new_state(),
            &heph::htaddr::parse_addr("//auth:app")?,
            second,
        )
        .await?;
    let refreshed = live.current().await?;
    assert_eq!(app.gh.tokens().len(), 3);
    assert_eq!(refreshed.fields["token"], app.gh.tokens()[2]);

    app.acquire(&app.ws.reopen()?).await?;
    assert_eq!(app.gh.tokens().len(), 4, "none was stored");
    app.assert_nothing_on_disk();
    Ok(())
}

/// The events of a run, which a terminal, a session or a report reads, hold no
/// secret, whether the run worked or failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gh_app_token_is_in_no_build_event() -> anyhow::Result<()> {
    let app = GhApp::start("heph.gh.present()").await;
    let consumer = heph::htmatcher::Matcher::Addr(heph::htaddr::parse_addr("//app:a")?);
    for (works, says) in [(true, "//app:a"), (false, "`private-tool`")] {
        if !works {
            app.gh.set(|s| s.repositories.clear());
        }
        // A new engine: this one still has the first token.
        let engine = app.ws.reopen()?;
        let (res, events) = common::run_drain_events(&engine, &consumer).await;
        let failed = match res {
            Ok(batch) => !batch.errors.is_empty(),
            Err(_) => true,
        };
        assert_eq!(failed, !works);
        let events = format!("{events:?}");
        assert!(events.contains(says), "no {says} in: {events}");
        assert_eq!(app.gh.leak_in(&events), None, "{events}");
    }
    assert_eq!(app.gh.tokens().len(), 1);
    Ok(())
}

/// When the app cannot be used, the error that the consumer's author reads holds the
/// source's own message, which crosses the plugin interface, and never a secret.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gh_app_token_failures_reach_the_consumer() -> anyhow::Result<()> {
    let app = GhApp::start("heph.gh.present()").await;
    let refused = async |what: &str, wants: &[&str]| -> anyhow::Result<()> {
        // A new engine, because one engine does not retry a failed acquire.
        let engine = app.ws.reopen()?;
        let err = expect_err(app.acquire(&engine).await, what);
        let msg = format!("{err:#}");
        for want in wants {
            assert!(msg.contains(want), "{what}: no {want:?} in: {msg}");
        }
        assert_eq!(app.gh.leak_in(&msg), None, "{what}: {msg}");
        Ok(())
    };
    app.gh.set(|s| s.repositories.clear());
    refused("no repository", &["//auth:app", "`private-tool`"]).await?;
    app.gh.set(|s| s.granted.clear());
    refused("no permission", &["does not grant `contents: read`"]).await?;
    app.gh.set(|s| s.owner = "globex".into());
    refused("not installed", &["is not installed on `acme`"]).await?;
    {
        let _bad = EnvVar::set(APP_KEY, "hunter2");
        refused("a bad key", &[APP_KEY, "holds no PEM private key"]).await?;
    }
    let _unset = EnvVar::unset(APP_KEY);
    refused(
        "no key",
        &[
            "no source applies here",
            &format!("{APP_KEY} unset"),
            "set HEPH_E2E_GH_APP_KEY to",
        ],
    )
    .await?;
    app.assert_nothing_on_disk();
    Ok(())
}
