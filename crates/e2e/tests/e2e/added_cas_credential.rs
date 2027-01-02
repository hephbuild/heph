//! The CAs added to this machine, for the commands that get or renew a credential
//! and for its sign-in commands (`docs/CREDENTIALS.md`, "Commands").
//!
//! `tests/credential.rs` tests the variables of the host and `pass_env`, because both
//! need the environment of the process.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::added_cas::{CA_1, Hangs, builder_with, cas, mark, wrap};
use super::added_cas_client::{Asked, Broken, Silent, machine, runner_target};
use super::cache_credential::capture_warnings;
use heph::engine::Engine;
use heph::engine::credential::{Acquired, Chain, parse_for_fetch, source_login};
use heph::engine::request_state::RequestState;
use heph::engine::sign_in_fixture::{Control, ScriptedTerminal, plugin};
use heph::htaddr::parse_addr;
use heph::plugincredential::CredentialDef;
use hexecrunner::machine::settings::{MachineConfig, Mode};
use hexecrunner::machine::variables::CaVars;
use hexecrunner::registry::{ExecRunner, Network, RunnerCtx};
use hplugin::credential::source::LoginRequest;
use htestkit::{Workspace, WorkspaceBuilder};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// The command of every credential here. It appends what it got to the file
/// `seen-$1`, and prints material.
const SEE: &str = r#"#!/bin/sh
{
  echo "ssl ${SSL_CERT_FILE:-none}"
  echo "aws ${AWS_CA_BUNDLE:-none}"
  [ ! -f "${SSL_CERT_FILE:-}" ] || cat "$SSL_CERT_FILE"
} >> "${0%/*}/seen-$1"
printf '{"token":"s3cret-token"}'
"#;

/// What [`SEE`] writes if it gets no variable.
const NOTHING: &str = "ssl none\naws none\n";

/// A builder whose config names `AWS_CA_BUNDLE`. Its engine also has the source
/// `fake.account`, which signs in itself.
fn builder(machine: MachineConfig) -> anyhow::Result<WorkspaceBuilder> {
    let vars = CaVars::new(["AWS_CA_BUNDLE".to_string()]);
    let control = Arc::new(Control::default());
    Ok(builder_with(machine, vars)?.with_plugin("fake", |_| Ok(plugin(control))))
}

/// Write `script` as an executable, and return its path.
fn write_script(ws: &Workspace, script: &str) -> anyhow::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let path = ws.dir.path().join("see");
    std::fs::write(&path, script)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    Ok(path)
}

/// The credential `name`. Its command is `see <name>`, and its sign-in command is
/// `see <name>-login`. `extra` has more arguments of the source.
fn exec(see: &Path, name: &str, extra: &str) -> String {
    let see = see.display();
    format!(
        r#"target(name = "{name}", driver = "auth.credential", ttl = "10m",
       sources = [heph.auth.exec(["{see}", "{name}"], login = [["{see}", "{name}-login"]],
                                 fields = {{"token": "token"}}, {extra})],
       present = {{"env": {{"TOKEN": "${{token}}"}}}})
"#
    )
}

/// The credential `account`. Its source runs `see login` to sign in, and
/// `see acquire` to get the material.
fn account(see: &Path) -> String {
    let see = see.display();
    format!(
        r#"target(name = "account", driver = "auth.credential",
       sources = [{{"kind": "fake.account", "config": {{
           "session": "s1", "account": "111", "roles": ["dev"], "cli": "{see}"}}}}],
       present = {{"env": {{"TOKEN": "${{token}}"}}}})
"#
    )
}

/// What the commands `see <verb>` got so far. Empty if none ran.
fn seen(ws: &Workspace, verb: &str) -> String {
    std::fs::read_to_string(ws.dir.path().join(format!("seen-{verb}"))).unwrap_or_default()
}

async fn acquire(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<Acquired> {
    let (rs, addr) = (engine.new_state(), parse_addr(addr)?);
    engine.acquire_credential(&rs, &addr, &Chain::root()).await
}

async fn declaration(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    addr: &str,
) -> anyhow::Result<CredentialDef> {
    let addr = parse_addr(addr)?;
    let spec = Arc::clone(engine).get_spec(Arc::clone(rs), &addr).await?;
    parse_for_fetch(&spec)
}

/// Sign in with the `login` of an `exec` source.
async fn run_login(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<()> {
    run_login_on(engine, &engine.new_state(), addr).await
}

async fn run_login_on(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    addr: &str,
) -> anyhow::Result<()> {
    let def = declaration(engine, rs, addr).await?;
    let source = def.sources.first().expect("a source");
    let argv = source_login(source).first().expect("a login");
    let status = engine
        .run_login(rs, &parse_addr(addr)?, source, argv)
        .await?;
    anyhow::ensure!(status.success(), "the login ended with {status}");
    Ok(())
}

/// Sign in with a source that signs in itself.
async fn source_sign_in(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    addr: &str,
) -> anyhow::Result<()> {
    let def = declaration(engine, rs, addr).await?;
    let request = LoginRequest {
        reauth: false,
        rechoose: false,
    };
    let (addr, terminal) = (parse_addr(addr)?, ScriptedTerminal::none());
    let login = engine.run_source_login(rs, &addr, &def, 0, request, &terminal);
    login.await.map(|_| ())
}

/// The value of `SSL_CERT_FILE` (`ssl`) or `AWS_CA_BUNDLE` (`aws`) in `got`.
fn value<'a>(got: &'a str, name: &str) -> &'a str {
    let mut lines = got.lines().filter_map(|l| l.split_once(' '));
    let value = lines.find_map(|(n, value)| (n == name).then_some(value));
    value.unwrap_or("the command did not run")
}

/// The value of `name` in the environment of this process, which the login of an
/// `exec` source has too, or else `other`.
fn of_the_shell(name: &str, other: &str) -> String {
    let value = std::env::var(name).ok().filter(|v| !v.is_empty());
    value.unwrap_or(other.to_string())
}

fn assert_main(got: &str, what: &str) {
    assert!(value(got, "ssl").contains("/machine/"), "{what}: {got}");
    assert!(got.contains(mark(CA_1)), "{what}: {got}");
}

/// Check that a command that does not have the environment of this process got both
/// variables, and that the bundle has the CA.
fn assert_bundle(got: &str, what: &str) {
    assert_main(got, what);
    assert_eq!(value(got, "aws"), value(got, "ssl"), "{what}");
}

/// Like [`assert_bundle`], for the login of an `exec` source.
fn assert_bundle_in_login(got: &str, what: &str) {
    assert_main(got, what);
    let aws = of_the_shell("AWS_CA_BUNDLE", value(got, "ssl"));
    assert_eq!(value(got, "aws"), aws, "{what}");
}

/// Check that the login of an `exec` source got nothing from heph.
fn assert_nothing_in_login(got: &str, what: &str) {
    for (name, variable) in [("ssl", "SSL_CERT_FILE"), ("aws", "AWS_CA_BUNDLE")] {
        assert_eq!(value(got, name), of_the_shell(variable, "none"), "{what}");
    }
}

/// Without the bundle, a source behind a proxy that intercepts TLS cannot get its
/// credential, and nobody can sign in there.
#[tokio::test]
async fn the_commands_of_a_source_and_of_its_sign_in_get_the_bundle() -> anyhow::Result<()> {
    let ws = builder(machine(&[CA_1])?)?.build()?;
    let see = write_script(&ws, SEE)?;
    ws.write_build_file("p", &(exec(&see, "c", "") + &account(&see)));
    acquire(&ws.engine, "//p:c").await?;
    assert_bundle(&seen(&ws, "c"), "the command of an exec source");
    run_login(&ws.engine, "//p:c").await?;
    assert_bundle_in_login(&seen(&ws, "c-login"), "the login of an exec source");
    source_sign_in(&ws.engine, &ws.engine.new_state(), "//p:account").await?;
    assert_bundle(&seen(&ws, "login"), "the login of a component");
    acquire(&ws.engine, "//p:account").await?;
    assert_bundle(&seen(&ws, "acquire"), "the command of a component");
    Ok(())
}

/// The bundle has the CA of the runner too.
#[tokio::test]
async fn under_a_wrap_runner_the_bundle_also_has_the_runners_ca() -> anyhow::Result<()> {
    let of_the_runner = tls_testkit::Interceptor::start()?;
    let ws = builder(machine(&[CA_1])?)?.build()?;
    let file = ws.dir.path().join("runner.pem");
    std::fs::write(&file, of_the_runner.ca_pem())?;
    let env = format!(r#"{{"SSL_CERT_FILE": "{}"}}"#, file.display());
    let see = write_script(&ws, SEE)?;
    let credential = exec(&see, "c", r#"runner = "//p:runner""#);
    ws.write_build_file("p", &(wrap("runner", &env) + &credential));
    acquire(&ws.engine, "//p:c").await?;
    run_login(&ws.engine, "//p:c").await?;
    assert_bundle(&seen(&ws, "c"), "c");
    assert_bundle_in_login(&seen(&ws, "c-login"), "c-login");
    for command in ["c", "c-login"] {
        let got = seen(&ws, command);
        assert!(got.contains(mark(of_the_runner.ca_pem())), "{command}");
    }
    Ok(())
}

/// A runner whose commands run on another machine, or that never says where they run.
struct Remote {
    answers: bool,
}

#[async_trait::async_trait]
impl ExecRunner for Remote {
    fn name(&self) -> &str {
        if self.answers { "elsewhere" } else { "hangs" }
    }

    async fn prepare(
        &self,
        _ctx: &RunnerCtx<'_>,
        rewrite: hexecrunner::SpecRewrite,
    ) -> anyhow::Result<hexecrunner::SpecRewrite> {
        Ok(rewrite)
    }

    async fn network(&self, _ctx: &RunnerCtx<'_>) -> anyhow::Result<Network> {
        if !self.answers {
            std::future::pending::<()>().await;
        }
        Ok(Network::OtherMachine)
    }
}

/// The file of the bundle can be missing where such a runner starts its commands. A
/// runner that fails or never answers must not stop a sign-in, and the warning about
/// it must not print a value of the credential.
#[tokio::test]
async fn without_a_known_machine_the_commands_run_with_nothing() -> anyhow::Result<()> {
    for (runner, warning) in [
        ("elsewhere", None),
        ("silent", Some("heph does not know on which machine")),
        (
            "asked",
            Some("could not tell which CAs the exec runner has"),
        ),
        ("hangs", Some("did not say within 5 seconds")),
    ] {
        let asked = Asked {
            times: Arc::default(),
            fails: true,
        };
        let ws = builder(machine(&[CA_1])?)?
            .with_exec_runner(Arc::new(Silent))
            .with_exec_runner(Arc::new(asked))
            .with_exec_runner(Arc::new(Remote { answers: true }))
            .with_exec_runner(Arc::new(Remote { answers: false }))
            .build()?;
        let see = write_script(&ws, SEE)?;
        let extra = r#"runner = "//p:runner", env = {"OWN": "s3cret-env"}"#;
        ws.write_build_file("p", &(runner_target(runner) + &exec(&see, "c", extra)));
        let (ran, log) = capture_warnings(async {
            run_login(&ws.engine, "//p:c").await?;
            acquire(&ws.engine, "//p:c").await
        })
        .await;
        ran?;
        assert_eq!(seen(&ws, "c"), NOTHING, "{runner}");
        assert_nothing_in_login(&seen(&ws, "c-login"), runner);
        if let Some(warning) = warning {
            assert!(log.contains(warning) && log.contains("//p:runner"), "{log}");
        }

        write_script(&ws, "#!/bin/sh\nexit 3\n")?;
        let failed = run_login(&ws.engine, "//p:c").await;
        let failed = failed.expect_err("a login that fails");
        for said in [log, format!("{failed:#}")] {
            assert!(!said.contains("s3cret"), "{runner}: {said}");
        }
    }
    Ok(())
}

/// The value of the credential stays if it is in the `env` of the source, in the
/// `transitive` env of its tools, or from a credential that the source names. With
/// its own `SSL_CERT_FILE`, a credential has chosen its CAs, so heph adds no other
/// variable.
#[tokio::test]
async fn a_ca_file_that_the_credential_sets_stays() -> anyhow::Result<()> {
    let (_dir, _, own) = cas()?;
    let own = own.display().to_string();
    for variable in ["AWS_CA_BUNDLE", "SSL_CERT_FILE"] {
        let ws = builder(machine(&[CA_1])?)?.build()?;
        let see = write_script(&ws, SEE)?;
        let set = format!(r#""env": {{"{variable}": "{own}"}}"#);
        let other = exec(&see, "other", "").replace(
            r#""env": {"#,
            &format!(r#""env": {{"{variable}": "{own}", "#),
        );
        let build = [
            exec(&see, "env", &format!("**{{{set}}}")),
            format!(
                r#"target(name = "tool", driver = "bash", out = "tool",
       run = '''echo '#!/bin/sh\nexec "{}" "$@"' > $OUT; chmod +x $OUT''',
       transitive = {{{set}}})
"#,
                see.display(),
            ),
            exec(Path::new("tool"), "tools", r#"tools = ["//p:tool"]"#),
            other,
            exec(&see, "nested", r#"credentials = ["//p:other"]"#),
        ];
        ws.write_build_file("p", &build.concat());
        for name in ["env", "tools", "nested"] {
            acquire(&ws.engine, &format!("//p:{name}")).await?;
        }
        for name in ["env", "tools"] {
            run_login(&ws.engine, &format!("//p:{name}")).await?;
        }
        for command in ["env", "tools", "nested", "env-login", "tools-login"] {
            let got = seen(&ws, command);
            let what = format!("{command} with {variable}");
            if variable == "AWS_CA_BUNDLE" {
                assert_eq!(value(&got, "aws"), own, "{what}");
                assert_main(&got, &what);
                continue;
            }
            assert_eq!(value(&got, "ssl"), own, "{what}");
            let aws = match command.ends_with("-login") {
                true => of_the_shell("AWS_CA_BUNDLE", "none"),
                false => "none".to_string(),
            };
            assert_eq!(value(&got, "aws"), aws, "{what}");
        }
    }
    Ok(())
}

/// On most machines there is nothing to add. There the commands run as before, and
/// heph does not ask a runner.
#[tokio::test]
async fn with_nothing_to_add_the_commands_are_unchanged() -> anyhow::Result<()> {
    let times = Arc::new(AtomicU32::new(0));
    let asked = Asked {
        times: Arc::clone(&times),
        fails: false,
    };
    let ws = builder(machine(&[])?)?
        .with_exec_runner(Arc::new(asked))
        .build()?;
    let see = write_script(&ws, SEE)?;
    let build = [
        runner_target("asked"),
        exec(&see, "c", ""),
        exec(&see, "wrapped", r#"runner = "//p:runner""#),
        account(&see),
    ];
    ws.write_build_file("p", &build.concat());
    acquire(&ws.engine, "//p:c").await?;
    acquire(&ws.engine, "//p:wrapped").await?;
    run_login(&ws.engine, "//p:wrapped").await?;
    source_sign_in(&ws.engine, &ws.engine.new_state(), "//p:account").await?;
    acquire(&ws.engine, "//p:account").await?;
    for command in ["c", "wrapped", "login", "acquire"] {
        assert_eq!(seen(&ws, command), NOTHING, "{command}");
    }
    assert_nothing_in_login(&seen(&ws, "wrapped-login"), "wrapped-login");
    assert_eq!(times.load(Ordering::SeqCst), 0, "heph asked the runner");
    Ok(())
}

/// The CAs are in no key. Otherwise a user has to sign in again when the CAs of the
/// machine change.
#[tokio::test]
async fn a_heph_without_the_cas_uses_the_same_material_and_sign_in() -> anyhow::Result<()> {
    let ws = builder(machine(&[CA_1])?)?.build()?;
    let see = write_script(&ws, SEE)?;
    let target = format!(
        "target(name = \"t\", driver = \"bash\", out = \"t.txt\", credentials = [\"//p:c\"], run = \"{} t > $OUT\")\n",
        see.display()
    );
    ws.write_build_file("p", &(exec(&see, "c", "") + &account(&see) + &target));
    source_sign_in(&ws.engine, &ws.engine.new_state(), "//p:account").await?;
    let beside = builder(MachineConfig::default())?.build_beside(&ws)?;
    for engine in [&ws.engine, &beside] {
        acquire(engine, "//p:c").await?;
        acquire(engine, "//p:account").await?;
        let all = heph::engine::OutputMatcher::All;
        let (rs, addr) = (engine.new_state(), parse_addr("//p:t")?);
        let options = Default::default();
        let run = Arc::clone(engine).result_addr(rs, &addr, all, &options);
        run.await?;
    }
    for command in ["c", "login", "acquire", "t"] {
        let got = seen(&ws, command);
        assert_bundle(&got, command);
        assert_eq!(got.matches("ssl ").count(), 1, "{command} ran again");
    }
    Ok(())
}

#[tokio::test]
async fn if_the_store_fails_the_commands_run_without_the_bundle() -> anyhow::Result<()> {
    let machine = MachineConfig {
        store: Arc::new(Broken),
        ..machine(&[])?
    };
    let ws = builder(machine)?.build()?;
    let see = write_script(&ws, SEE)?;
    ws.write_build_file("p", &(exec(&see, "c", "") + &account(&see)));
    let (ran, log) = capture_warnings(async {
        acquire(&ws.engine, "//p:c").await?;
        source_sign_in(&ws.engine, &ws.engine.new_state(), "//p:account").await
    })
    .await;
    ran?;
    for command in ["c", "login"] {
        assert_eq!(seen(&ws, command), NOTHING, "{command}");
    }
    assert!(log.contains("the store is broken"), "{log}");
    Ok(())
}

/// heph waits 5 seconds for the store. A cancel or the `timeout` of the source must
/// not wait that long.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_or_a_timeout_ends_a_command_that_waits_for_the_store() -> anyhow::Result<()> {
    const AT_ONCE: Duration = Duration::from_secs(4);
    let hanging = |store: &Arc<Hangs>| MachineConfig {
        mode: Mode::Auto,
        store: Arc::clone(store) as _,
        ..MachineConfig::default()
    };
    for command in ["c", "c-login", "login"] {
        let store = Arc::new(Hangs::default());
        let ws = builder(hanging(&store))?.build()?;
        let see = write_script(&ws, SEE)?;
        ws.write_build_file("p", &(exec(&see, "c", "") + &account(&see)));
        let rs = ws.engine.new_state();
        let run = async {
            match command {
                "login" => return source_sign_in(&ws.engine, &rs, "//p:account").await,
                "c-login" => return run_login_on(&ws.engine, &rs, "//p:c").await,
                _ => {}
            }
            let (addr, chain) = (parse_addr("//p:c")?, Chain::root());
            let acquired = ws.engine.acquire_credential(&rs, &addr, &chain);
            acquired.await.map(|_| ())
        };
        let cancel = async {
            store.0.notified().await;
            rs.ctoken().cancel();
            Instant::now()
        };
        // If heph never asks the store, `cancel` never ends.
        let both = async { tokio::join!(run, cancel) };
        let (run, cancelled) = tokio::time::timeout(Duration::from_secs(60), both).await?;
        let took = cancelled.elapsed();
        let e = run.expect_err("a cancelled command");
        let is_cancel = hcore::hmemoizer::find::<hplugin::error::CancelledError>(&e);
        assert!(is_cancel.is_some(), "{command}: {e:#}");
        assert!(took < AT_ONCE, "{command}: {took:?}");
        assert_eq!(seen(&ws, command), "", "{command} ran");
    }

    let ws = builder(hanging(&Arc::default()))?.build()?;
    let see = write_script(&ws, SEE)?;
    ws.write_build_file("p", &exec(&see, "c", r#"timeout = "1s""#));
    let started = Instant::now();
    let e = acquire(&ws.engine, "//p:c").await.expect_err("a timeout");
    assert!(started.elapsed() < AT_ONCE, "{:?}", started.elapsed());
    assert!(format!("{e:#}").contains("timed out after 1s"), "{e:#}");
    assert_eq!(seen(&ws, "c"), "", "the command ran");
    Ok(())
}
