//! A credential source that signs in itself (the engine's fixture
//! `fake.account`), end to end: the generation a run reads once and keys
//! the store with, `Engine::run_source_login` driving the source under the
//! state's lock with a scripted terminal, the `tmp/` sweep, and logout.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{Extras, Link, Workspace};
use heph::engine::credential::{
    AcquireFailed, Acquired, AuthRequiredError, Chain, SignInRecheckRaced, SourceLogin,
    parse_for_fetch,
};
use heph::engine::credential_state::{Hold, write_pause};
use heph::engine::sign_in_fixture::{Control, ScriptedTerminal};
use heph::htaddr::{Addr, parse_addr};
use hplugin::credential::source::{ChoiceFrom, HostRefusal, LoginRequest};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// `config` for account `account` in session `s1`, offering `roles`.
fn account(account: &str, roles: &[&str], extra: &str) -> String {
    let roles: Vec<String> = roles.iter().map(|r| format!("{r:?}")).collect();
    format!(
        r#"{{"kind": "fake.account", "config": {{"session": "s1", "account": "{account}",
             "roles": [{}]{extra}}}}}"#,
        roles.join(", ")
    )
}

/// A workspace with the fixture registered and `//auth:<name>` for each
/// `(name, source)`, presented as `TOKEN_<NAME>` and `ROLE_<NAME>`.
fn workspace(control: &Arc<Control>, creds: &[(&str, String)]) -> Workspace {
    let ws = Workspace::with_extras(Extras {
        sign_in: Some(Arc::clone(control)),
        ..Default::default()
    });
    let mut build = String::new();
    for (name, source) in creds {
        let upper = name.to_ascii_uppercase();
        build.push_str(&format!(
            "target(name = \"{name}\", driver = \"auth.credential\", sources = [{source}],\n\
             present = {{\"env\": {{\"TOKEN_{upper}\": \"${{token}}\", \
             \"ROLE_{upper}\": \"${{role}}\"}}}})\n"
        ));
    }
    ws.write_build_file("auth", &build);
    ws
}

pub(crate) fn addr(name: &str) -> Addr {
    parse_addr(&format!("//auth:{name}")).expect("addr")
}

/// What the next `heph` sees: nothing held in this process.
pub(crate) fn next_invocation(ws: &Workspace) {
    ws.engine.forget_credentials();
}

pub(crate) async fn acquire(ws: &Workspace, name: &str) -> anyhow::Result<Acquired> {
    let rs = ws.engine.new_state();
    ws.engine
        .acquire_credential(&rs, &addr(name), &Chain::root())
        .await
}

pub(crate) fn field(acquired: &Acquired, name: &str) -> String {
    acquired
        .material
        .fields
        .get(name)
        .cloned()
        .unwrap_or_default()
}

/// `heph auth login` of `//auth:<name>`'s first source, in its own request.
async fn login_in(
    ws: &Workspace,
    rs: &Arc<heph::engine::request_state::RequestState>,
    name: &str,
    req: LoginRequest,
    terminal: &ScriptedTerminal,
) -> anyhow::Result<SourceLogin> {
    let addr = addr(name);
    let spec = Arc::clone(&ws.engine)
        .get_spec(Arc::clone(rs), &addr)
        .await?;
    let def = parse_for_fetch(&spec)?;
    ws.engine
        .run_source_login(rs, &addr, &def, 0, req, terminal)
        .await
}

pub(crate) async fn login(
    ws: &Workspace,
    name: &str,
    req: LoginRequest,
    terminal: &ScriptedTerminal,
) -> anyhow::Result<SourceLogin> {
    login_in(ws, &ws.engine.new_state(), name, req, terminal).await
}

/// `//auth:<name>`'s state directory.
pub(crate) async fn state_dir(ws: &Workspace, name: &str) -> PathBuf {
    let rs = ws.engine.new_state();
    let spec = Arc::clone(&ws.engine)
        .get_spec(Arc::clone(&rs), &addr(name))
        .await
        .expect("spec");
    let def = parse_for_fetch(&spec).expect("def");
    ws.engine
        .source_sign_in(&rs, def.sources.first().expect("source"))
        .await
        .expect("sign-in")
        .expect("a sign-in")
        .state
        .dir()
        .to_path_buf()
}

fn generation(dir: &Path) -> Option<Vec<u8>> {
    std::fs::read(dir.join("generation")).ok()
}

pub(crate) fn tmp_is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir.join("tmp")).map_or(true, |mut d| d.next().is_none())
}

#[expect(clippy::panic, reason = "a test helper failing its test")]
pub(crate) fn auth_required(e: &anyhow::Error) -> &AuthRequiredError {
    hcore::hmemoizer::find::<AuthRequiredError>(e)
        .unwrap_or_else(|| panic!("not a sign-in error: {e:#}"))
}

#[expect(clippy::panic, reason = "a test helper failing its test")]
pub(crate) fn signed_in(outcome: SourceLogin) -> hplugin::credential::source::SignInReport {
    match outcome {
        SourceLogin::SignedIn { report, .. } => report,
        SourceLogin::Applies => panic!("the login did nothing"),
    }
}

pub(crate) const PLAIN: LoginRequest = LoginRequest {
    reauth: false,
    rechoose: false,
};
pub(crate) const FORCE: LoginRequest = LoginRequest {
    reauth: true,
    rechoose: true,
};

/// A login bumps the generation before it calls the source and again after.
/// It also forgets what was held, and records the report.
#[tokio::test]
async fn login_drives_component_source() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev", "ops"], ""))]);
    let dir = state_dir(&ws, "a").await;

    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    *control.hold.lock() = Some(Arc::clone(&hold));
    let terminal = ScriptedTerminal::tty(&["2"]);
    let (outcome, during) = tokio::join!(login(&ws, "a", PLAIN, &terminal), async {
        control.entered.notified().await;
        let during = generation(&dir);
        hold.add_permits(1);
        during
    });
    let report = signed_in(outcome?);
    let after = generation(&dir);
    assert!(during.is_some(), "bumped before the source ran");
    assert!(after.is_some() && after != during, "bumped again after it");
    let (id, chosen) = report.selections.first().expect("a selection");
    assert_eq!(
        (id.as_str(), chosen.value.as_str(), chosen.from),
        ("role", "ops", ChoiceFrom::Prompt)
    );
    let meta = std::fs::read_to_string(dir.join("meta.json"))?;
    assert!(
        meta.contains("\"fake.account\"") && meta.contains("ops"),
        "{meta}"
    );
    assert!(
        terminal.holds.lock().contains(&Hold::Output),
        "{:?}",
        terminal.holds.lock()
    );
    assert!(tmp_is_empty(&dir), "tmp/ is swept after a login");

    let got = acquire(&ws, "a").await?;
    assert_eq!(
        (field(&got, "token"), field(&got, "role")),
        ("tok-1".into(), "ops".into())
    );
    Ok(())
}

/// When nobody ever signed in, a build fails with the sign-in hint, not with
/// "no source applies", and names why.
#[tokio::test]
async fn signed_out_component_shows_login_hint() {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    let e = acquire(&ws, "a").await.expect_err("signed out");
    let auth = auth_required(&e);
    assert!(auth.login.is_empty(), "{:?}", auth.login);
    assert_eq!(auth.reason.as_deref(), Some("not signed in"));
    assert_eq!(auth.hint().text, "run `heph auth login //auth:a`");
    assert_eq!(control.acquires.load(Ordering::SeqCst), 0);
}

/// A state with no generation counts as signed out before the store is
/// read, so material stored under the old generation is not served.
#[tokio::test]
async fn absent_generation_is_signed_out_before_store() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    acquire(&ws, "a").await?;
    let acquires = control.acquires.load(Ordering::SeqCst);
    let dir = state_dir(&ws, "a").await;
    std::fs::remove_file(dir.join("generation"))?;
    next_invocation(&ws);
    let e = acquire(&ws, "a").await.expect_err("signed out");
    auth_required(&e);
    assert_eq!(control.acquires.load(Ordering::SeqCst), acquires);
    Ok(())
}

/// `//auth:<name>`'s sign-in as `heph auth status` reads it.
async fn sign_in_status(
    ws: &Workspace,
    name: &str,
) -> anyhow::Result<Option<heph::engine::credential::CredentialSignInStatus>> {
    let rs = ws.engine.new_state();
    let spec = Arc::clone(&ws.engine)
        .get_spec(Arc::clone(&rs), &addr(name))
        .await?;
    let def = parse_for_fetch(&spec)?;
    let src = def.sources.first().expect("source");
    ws.engine.sign_in_status(&rs, &addr(name), src).await
}

/// Three accounts share session `s1`. Each reports its own account and its
/// own stored role, or that none is chosen, whichever signed in last. All
/// three name the same state. After a sign-out, none reports a sign-in.
#[tokio::test]
async fn sign_in_status_is_each_credentials_own() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(
        &control,
        &[
            ("a", account("111", &["dev"], "")),
            ("b", account("222", &["ops"], "")),
            ("c", account("333", &["dev"], "")),
        ],
    );
    assert!(sign_in_status(&ws, "a").await?.is_none(), "signed out");
    for name in ["a", "b"] {
        signed_in(login(&ws, name, PLAIN, &ScriptedTerminal::none()).await?);
    }
    next_invocation(&ws);
    let a = sign_in_status(&ws, "a").await?.expect("a signed-in state");
    let b = sign_in_status(&ws, "b").await?.expect("a signed-in state");
    let c = sign_in_status(&ws, "c").await?.expect("a signed-in state");
    let role = |s: &heph::engine::credential::CredentialSignInStatus| {
        s.selections
            .iter()
            .map(|(id, c)| (id.clone(), c.value.clone(), c.from))
            .collect::<Vec<_>>()
    };
    assert_eq!(a.subject, "account 111");
    assert_eq!(role(&a), [("role".into(), "dev".into(), ChoiceFrom::Only)]);
    assert!(a.unchosen.is_empty());
    assert_eq!(b.subject, "account 222");
    assert_eq!(role(&b), [("role".into(), "ops".into(), ChoiceFrom::Only)]);
    assert_eq!(c.subject, "account 333");
    assert!(c.selections.is_empty());
    assert_eq!(c.unchosen, ["role"]);
    assert_eq!(a.state_dir, b.state_dir);
    assert_eq!(a.state_dir, c.state_dir);
    assert_eq!(a.session.subject, "session s1");
    assert_eq!(a.session.session_expires, None);
    Ok(())
}

/// A run reads a state's generation once, however many credentials and
/// consumers share it.
#[tokio::test]
async fn generation_read_once_per_run() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(
        &control,
        &[
            ("a", account("111", &["dev"], "")),
            ("b", account("222", &["dev"], "")),
            ("c", account("333", &["dev"], "")),
        ],
    );
    for name in ["a", "b", "c"] {
        signed_in(login(&ws, name, PLAIN, &ScriptedTerminal::none()).await?);
    }
    ws.write_build_file(
        "app",
        r#"
target(name = "use", driver = "bash", out = "o.txt",
       credentials = ["//auth:a", "//auth:b", "//auth:c"],
       run = 'echo "$TOKEN_A" > o.txt', cache = False)
"#,
    );
    next_invocation(&ws);
    let before = ws.engine.sign_in_generation_reads_for_tests();
    ws.run("//app:use").await?;
    assert_eq!(ws.engine.sign_in_generation_reads_for_tests() - before, 1);
    Ok(())
}

/// A login that lands during a run does not split the run's keys. The next
/// run has different keys.
#[tokio::test]
async fn generation_change_mid_run_does_not_split_keys() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(
        &control,
        &[
            ("a", account("111", &["dev"], "")),
            ("b", account("222", &["dev"], "")),
        ],
    );
    for name in ["a", "b"] {
        signed_in(login(&ws, name, PLAIN, &ScriptedTerminal::none()).await?);
    }
    next_invocation(&ws);
    let run = ws.engine.new_state();
    ws.engine
        .acquire_credential(&run, &addr("a"), &Chain::root())
        .await?;
    // Another `heph auth login` lands while the run is open.
    signed_in(login(&ws, "a", FORCE, &ScriptedTerminal::none()).await?);
    let b_in_run = ws
        .engine
        .acquire_credential(&run, &addr("b"), &Chain::root())
        .await?;
    next_invocation(&ws);
    let b_next = acquire(&ws, "b").await?;
    assert_ne!(
        b_in_run.key, b_next.key,
        "the next run reads the new generation"
    );
    // The run keeps the generation it read before the login: its `b` is keyed
    // under it, as its `a` was.
    next_invocation(&ws);
    let again = ws
        .engine
        .acquire_credential(&run, &addr("b"), &Chain::root())
        .await?;
    assert_eq!(again.key, b_in_run.key);
    Ok(())
}

/// A build's acquire cannot prompt. When no login made a choice, the build
/// asks for a sign-in, and only a login can make the choice. A login without
/// a terminal gets the typed refusal that names the variable. The test
/// `the_terminal_and_a_choice_are_refused_outside_a_login` in plugin-runtime
/// covers the refusal of `choose` over the plugin interface itself.
#[tokio::test]
async fn choose_unavailable_outside_login() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev", "ops"], ""))]);
    let terminal = ScriptedTerminal::none();
    let e = login(&ws, "a", PLAIN, &terminal)
        .await
        .expect_err("no terminal to choose with");
    match hcore::hmemoizer::find::<HostRefusal>(&e) {
        Some(HostRefusal::ChoiceUnavailable(c)) => {
            assert_eq!(c.var, "HEPH_FAKE_ROLE_111");
            assert_eq!(c.options, ["dev", "ops"]);
        }
        other => panic!("not ChoiceUnavailable: {other:?}: {e:#}"),
    }
    // The session is signed in, the role is not: a build says so.
    let e = acquire(&ws, "a").await.expect_err("no role");
    let auth = auth_required(&e);
    assert!(
        auth.reason
            .as_deref()
            .is_some_and(|r| r.contains("no role chosen")),
        "{e:#}"
    );
    // A missing choice is not an expired session: the login that makes the
    // choice does not sign in again.
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::tty(&["dev"])).await?);
    assert_eq!(
        control.requests.lock().last().map(|r| r.reauth),
        Some(false)
    );
    Ok(())
}

/// A refusal that the source ignores still ends the login with that refusal,
/// and nothing is recorded as signed in. This holds for an in-process source
/// as it does over the plugin interface.
#[tokio::test]
async fn swallowed_refusal_still_ends_the_login() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(
        &control,
        &[(
            "a",
            account("111", &["dev", "ops"], r#", "swallow_refusal": True"#),
        )],
    );
    let e = login(&ws, "a", PLAIN, &ScriptedTerminal::none())
        .await
        .expect_err("the refusal ends it");
    assert!(
        matches!(
            hcore::hmemoizer::find::<HostRefusal>(&e),
            Some(HostRefusal::ChoiceUnavailable(_))
        ),
        "{e:#}"
    );
    assert!(!state_dir(&ws, "a").await.join("meta.json").exists());
    Ok(())
}

/// A login that stores a choice and then fails leaves the old material
/// unreachable: the next acquire runs the source.
#[tokio::test]
async fn cancelled_login_does_not_serve_old_role() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev", "ops"], ""))]);
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::tty(&["dev"])).await?);
    assert_eq!(field(&acquire(&ws, "a").await?, "role"), "dev");
    control.fail_after_choice.store(true, Ordering::SeqCst);
    let rechoose = LoginRequest {
        reauth: false,
        rechoose: true,
    };
    login(&ws, "a", rechoose, &ScriptedTerminal::tty(&["ops"]))
        .await
        .expect_err("fails after the choice");
    next_invocation(&ws);
    let acquires = control.acquires.load(Ordering::SeqCst);
    let got = acquire(&ws, "a").await?;
    assert_eq!(control.acquires.load(Ordering::SeqCst), acquires + 1);
    assert_eq!(field(&got, "role"), "ops", "never the old role's material");
    Ok(())
}

/// How a login ends when another run acquired material during it.
#[derive(Clone, Copy)]
enum Ends {
    Fails,
    Cancelled,
}

/// While a login is in progress, another run can mint material from the
/// state as it was (the old token and role). That material is never served
/// once the login has ended, however it ended.
async fn login_ending_rekeys_material_minted_during_it(ends: Ends) -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev", "ops"], ""))]);
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::tty(&["dev"])).await?);
    control
        .fail_after_choice
        .store(matches!(ends, Ends::Fails), Ordering::SeqCst);
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    *control.hold.lock() = Some(Arc::clone(&hold));
    let terminal = ScriptedTerminal::tty(&["ops"]);
    let mut running = Box::pin(login(&ws, "a", FORCE, &terminal));
    tokio::select! {
        outcome = &mut running => panic!("the login ended before its sign-in step: {outcome:?}"),
        () = control.entered.notified() => {}
    }
    // Another invocation, while the login waits after its sign-in step.
    next_invocation(&ws);
    let during = acquire(&ws, "a").await?;
    assert_eq!(
        (field(&during, "token"), field(&during, "role")),
        ("tok-1".to_owned(), "dev".to_owned()),
        "minted from the state as it was"
    );
    match ends {
        Ends::Fails => {
            hold.add_permits(1);
            running.await.expect_err("fails after the choice");
        }
        Ends::Cancelled => drop(running),
    }
    next_invocation(&ws);
    let acquires = control.acquires.load(Ordering::SeqCst);
    let after = acquire(&ws, "a").await?;
    assert_eq!(
        control.acquires.load(Ordering::SeqCst),
        acquires + 1,
        "what was minted during the login is not served"
    );
    assert_ne!(after.key, during.key);
    if matches!(ends, Ends::Fails) {
        assert_eq!(
            (field(&after, "token"), field(&after, "role")),
            ("tok-2".to_owned(), "ops".to_owned())
        );
    }
    Ok(())
}

#[tokio::test]
async fn failed_login_rekeys_material_minted_during_it() -> anyhow::Result<()> {
    login_ending_rekeys_material_minted_during_it(Ends::Fails).await
}

#[tokio::test]
async fn cancelled_login_rekeys_material_minted_during_it() -> anyhow::Result<()> {
    login_ending_rekeys_material_minted_during_it(Ends::Cancelled).await
}

/// A workspace whose `//auth:a` runs `cli` (see [`cli_with_login`]).
fn workspace_with_cli(control: &Arc<Control>, cli: &Path) -> Workspace {
    let ws = Workspace::with_extras(Extras {
        sign_in: Some(Arc::clone(control)),
        ..Default::default()
    });
    let source = account(
        "111",
        &["dev"],
        &format!(", \"cli\": {:?}", cli.display().to_string()),
    );
    ws.write_build_file(
        "auth",
        &format!(
            "target(name = \"a\", driver = \"auth.credential\", sources = [{source}],\n\
             present = {{\"env\": {{\"TOKEN\": \"${{token}}\"}}}})\n"
        ),
    );
    ws
}

/// A CLI whose `login` runs `body` in `$HOME` (the state's `home/`) and
/// whose `acquire` succeeds.
fn cli_with_login(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("login-cli");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nmkdir -p \"$HOME\"\ncase \"$1\" in\n  login) {body} ;;\nesac\nexit 0\n"
        ),
    )
    .expect("write the CLI");
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

/// The user's Ctrl-C at an interactive sign-in command cancels the login
/// (exit 130) and does not report it as failed. This holds whether the CLI
/// dies of the signal or exits with 130 itself.
#[tokio::test]
async fn interactive_ctrl_c_cancels_the_login() -> anyhow::Result<()> {
    for body in ["kill -INT $$", "exit 130"] {
        let control = Arc::new(Control::default());
        let scratch = hcore::fsutil::tempdir()?;
        let ws = workspace_with_cli(&control, &cli_with_login(scratch.path(), body));
        let e = login(&ws, "a", PLAIN, &ScriptedTerminal::tty(&[]))
            .await
            .expect_err("interrupted");
        assert!(
            hcore::hmemoizer::find::<hplugin::error::CancelledError>(&e).is_some(),
            "{body}: {e:#}"
        );
    }
    Ok(())
}

/// A login dropped while its interactive command runs stops the command,
/// and gives the terminal back only once the command is gone.
#[tokio::test]
async fn dropped_interactive_command_is_killed_before_the_terminal_returns() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let scratch = hcore::fsutil::tempdir()?;
    let cli = cli_with_login(
        scratch.path(),
        "echo $$ > \"$HOME/pid.tmp\"; mv \"$HOME/pid.tmp\" \"$HOME/pid\"; exec sleep 600",
    );
    let ws = workspace_with_cli(&control, &cli);
    let dir = state_dir(&ws, "a").await;
    let terminal = ScriptedTerminal::tty(&[]);
    let pid_file = dir.join("home").join("pid");
    let mut running = Box::pin(login(&ws, "a", PLAIN, &terminal));
    let pid: i32 = tokio::select! {
        outcome = &mut running => panic!("the login ended: {outcome:?}"),
        pid = async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&pid_file) {
                    break text.trim().parse::<i32>().expect("a pid");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        } => pid,
    };
    assert_eq!(terminal.held.load(Ordering::SeqCst), 1);
    drop(running);
    // SAFETY: signal 0 sends nothing; it asks whether `pid` exists.
    let alive = |pid: i32| unsafe { libc::kill(pid, 0) } == 0;
    tokio::time::timeout(Duration::from_secs(30), async {
        while terminal.held.load(Ordering::SeqCst) > 0 {
            // The terminal is still held while the command lives.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the terminal came back");
    assert!(
        !alive(pid),
        "the command is gone before the terminal returns"
    );
    Ok(())
}

/// Material that a run acquires after a login landed is filed under the
/// generation the run read first, and is never served as current.
#[tokio::test]
async fn generation_read_before_choice() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(
        &control,
        &[
            ("a", account("111", &["dev", "ops"], "")),
            ("b", account("222", &["dev"], "")),
        ],
    );
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::tty(&["dev"])).await?);
    signed_in(login(&ws, "b", PLAIN, &ScriptedTerminal::none()).await?);
    next_invocation(&ws);
    let run = ws.engine.new_state();
    ws.engine
        .acquire_credential(&run, &addr("b"), &Chain::root())
        .await?;
    let rechoose = LoginRequest {
        reauth: false,
        rechoose: true,
    };
    signed_in(login(&ws, "a", rechoose, &ScriptedTerminal::tty(&["ops"])).await?);
    let in_run = ws
        .engine
        .acquire_credential(&run, &addr("a"), &Chain::root())
        .await?;
    next_invocation(&ws);
    let acquires = control.acquires.load(Ordering::SeqCst);
    let next = acquire(&ws, "a").await?;
    assert_ne!(in_run.key, next.key);
    assert_eq!(control.acquires.load(Ordering::SeqCst), acquires + 1);
    assert_eq!(field(&next, "role"), "ops");
    Ok(())
}

/// Accounts `111` (`//auth:a`, roles dev and ops) and `222` (`//auth:b`,
/// role dev) in one session, with `b` signed in and acquired once. `a_extra`
/// is appended to `a`'s config.
async fn shared_session(
    control: &Arc<Control>,
    a_extra: &str,
) -> anyhow::Result<(Workspace, Acquired)> {
    let ws = workspace(
        control,
        &[
            ("a", account("111", &["dev", "ops"], a_extra)),
            ("b", account("222", &["dev"], "")),
        ],
    );
    signed_in(login(&ws, "b", PLAIN, &ScriptedTerminal::none()).await?);
    next_invocation(&ws);
    let b = acquire(&ws, "b").await?;
    Ok((ws, b))
}

/// `//auth:b` acquired by the next invocation: whether the source ran, and
/// what it got.
async fn b_again(ws: &Workspace, control: &Control) -> anyhow::Result<(bool, Acquired)> {
    next_invocation(ws);
    let acquires = control.acquires.load(Ordering::SeqCst);
    let b = acquire(ws, "b").await?;
    Ok((control.acquires.load(Ordering::SeqCst) != acquires, b))
}

/// A login that only chooses for its own account cannot change who is signed
/// in to the session. So it re-keys that account's credentials alone, and
/// another account on the same session is still served from the store.
#[tokio::test]
async fn a_login_choosing_for_one_account_keeps_another_served() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let (ws, b) = shared_session(&control, "").await?;
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::tty(&["dev"])).await?);
    let (ran, again) = b_again(&ws, &control).await?;
    assert!(!ran, "b is served from the store");
    assert_eq!(again.key, b.key);
    assert_eq!(field(&acquire(&ws, "a").await?, "role"), "dev");
    Ok(())
}

#[tokio::test]
async fn a_rechoose_rekeys_its_own_account_only() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let (ws, b) = shared_session(&control, "").await?;
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::tty(&["dev"])).await?);
    next_invocation(&ws);
    let a = acquire(&ws, "a").await?;
    let rechoose = LoginRequest {
        reauth: false,
        rechoose: true,
    };
    signed_in(login(&ws, "a", rechoose, &ScriptedTerminal::tty(&["ops"])).await?);
    let (ran, again) = b_again(&ws, &control).await?;
    assert!(!ran, "b is served from the store");
    assert_eq!(again.key, b.key);
    let acquires = control.acquires.load(Ordering::SeqCst);
    let a_after = acquire(&ws, "a").await?;
    assert_eq!(control.acquires.load(Ordering::SeqCst), acquires + 1);
    assert_ne!(a_after.key, a.key);
    assert_eq!(field(&a_after, "role"), "ops");
    Ok(())
}

/// A login that re-authenticates may sign someone else in, so every account
/// on the session re-keys.
#[tokio::test]
async fn a_forced_login_rekeys_every_account() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let (ws, b) = shared_session(&control, "").await?;
    signed_in(login(&ws, "a", FORCE, &ScriptedTerminal::tty(&["dev"])).await?);
    let (ran, again) = b_again(&ws, &control).await?;
    assert!(ran, "b re-keyed");
    assert_ne!(again.key, b.key);
    Ok(())
}

/// A login that ran an interactive command re-keys every account on the
/// session, because the user may have signed in as someone else.
#[tokio::test]
async fn an_interactive_login_rekeys_every_account() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let scratch = hcore::fsutil::tempdir()?;
    let cli = cli_with_login(
        scratch.path(),
        "touch \"$HOME/started\"; i=0; while [ ! -f \"$HOME/go\" ]; do \
         [ $i -lt 6000 ] || exit 7; i=$((i+1)); sleep 0.02; done",
    );
    let (ws, b) = shared_session(
        &control,
        &format!(", \"cli\": {:?}", cli.display().to_string()),
    )
    .await?;
    let home = state_dir(&ws, "a").await.join("home");
    let terminal = ScriptedTerminal::tty(&["dev"]);
    let mut running = Box::pin(login(&ws, "a", PLAIN, &terminal));
    tokio::time::timeout(Duration::from_secs(60), async {
        tokio::select! {
            outcome = &mut running => panic!("the login ended: {outcome:?}"),
            () = async {
                while !home.join("started").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
    })
    .await
    .expect("the command started");
    // `b` re-keys already while the command runs. So if the login is killed
    // here, nothing minted before it is served.
    let (ran, during) = b_again(&ws, &control).await?;
    assert!(ran, "b re-keyed as the command started");
    assert_ne!(during.key, b.key);
    std::fs::write(home.join("go"), b"")?;
    signed_in(
        tokio::time::timeout(Duration::from_secs(60), running)
            .await
            .expect("the login ends")?,
    );
    let (ran, after) = b_again(&ws, &control).await?;
    assert!(ran, "b re-keyed again as the login ended");
    assert_ne!(after.key, during.key);
    Ok(())
}

/// A source is refused when it makes or reads a choice in a scope that its
/// sign-in does not declare. Its material would not re-key when that choice
/// changes.
#[tokio::test]
async fn a_choice_outside_the_declared_scopes_is_refused() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let (ws, _b) = shared_session(&control, r#", "ask_scope": "999""#).await?;
    let is_choice_refusal = |e: &anyhow::Error| {
        matches!(
            hcore::hmemoizer::find::<HostRefusal>(e),
            Some(HostRefusal::Choice { reason }) if reason.contains("999")
        )
    };
    let e = login(&ws, "a", PLAIN, &ScriptedTerminal::tty(&["dev"]))
        .await
        .expect_err("asked outside its scopes");
    assert!(is_choice_refusal(&e), "login: {e:#}");
    next_invocation(&ws);
    let e = acquire(&ws, "a")
        .await
        .expect_err("read outside its scopes");
    assert!(is_choice_refusal(&e), "acquire: {e:#}");
    Ok(())
}

/// A credential derived from one that signs in is keyed under its parent's
/// key, and so under the generation: a new login re-keys it.
#[tokio::test]
async fn relogin_rekeys_derived_credentials() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    ws.write_build_file(
        "derived",
        r#"
target(name = "d", driver = "auth.credential", ttl = "1h",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"t\":\"%s\"}' \"$TOKEN_A\""],
                                 fields = {"t": "t"}, credentials = ["//auth:a"])],
       present = {"env": {"T": "${t}"}})
"#,
    );
    let d = parse_addr("//derived:d")?;
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    let rs = ws.engine.new_state();
    let first = ws
        .engine
        .acquire_credential(&rs, &d, &Chain::root())
        .await?;
    assert_eq!(field(&first, "t"), "tok-1");
    signed_in(login(&ws, "a", FORCE, &ScriptedTerminal::none()).await?);
    next_invocation(&ws);
    let rs = ws.engine.new_state();
    let after = ws
        .engine
        .acquire_credential(&rs, &d, &Chain::root())
        .await?;
    assert_eq!(
        field(&after, "t"),
        "tok-2",
        "the derived credential re-keyed"
    );
    Ok(())
}

/// The store files of `addr`'s entries, by the `addr` each records.
fn store_files_of(ws: &Workspace, addr: &Addr) -> anyhow::Result<Vec<PathBuf>> {
    let root = ws.engine.home.join("auth");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&root)? {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        if v.pointer("/addr").and_then(serde_json::Value::as_str) == Some(&addr.format()) {
            files.push(path);
        }
    }
    Ok(files)
}

/// `heph auth login --force` re-keys what was derived under the credential
/// and also removes it from disk. Otherwise the file of an entry minted under
/// the old session stays there, unreachable, until it expires.
#[tokio::test]
async fn a_forced_login_removes_derived_entries_from_disk() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    ws.write_build_file(
        "derived",
        r#"
target(name = "d", driver = "auth.credential", ttl = "1h",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"t\":\"%s\"}' \"$TOKEN_A\""],
                                 fields = {"t": "t"}, credentials = ["//auth:a"])],
       present = {"env": {"T": "${t}"}})
"#,
    );
    let d = parse_addr("//derived:d")?;
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    ws.engine
        .acquire_credential(&ws.engine.new_state(), &d, &Chain::root())
        .await?;
    let files = store_files_of(&ws, &d)?;
    assert_eq!(files.len(), 1, "the derived entry is on disk: {files:?}");

    signed_in(login(&ws, "a", FORCE, &ScriptedTerminal::none()).await?);
    assert!(
        files.iter().all(|f| !f.exists()),
        "the derived entry's file is removed by the forced login"
    );
    assert_eq!(store_files_of(&ws, &d)?, Vec::<PathBuf>::new());
    Ok(())
}

/// Why `heph auth login` signs `//auth:a` in again, once a credential
/// derived under it is on disk.
#[derive(Clone, Copy, Debug)]
enum SignsInAgain {
    /// The session was logged out: the source has nothing to read.
    SignedOut,
    /// The login fails after its sign-in step.
    Fails,
    /// The session returns material that has already expired. The re-check
    /// finds this and signs in again, with a new authentication.
    Lapsed,
}

/// Every login that signs in again without `--force` removes from disk what
/// was derived under the credential, as `--force` does. That includes a login
/// that ends without finishing.
async fn a_plain_login_removes_derived_entries(why: SignsInAgain) -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    ws.write_build_file(
        "derived",
        r#"
target(name = "d", driver = "auth.credential", ttl = "1h",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"t\":\"%s\"}' \"$TOKEN_A\""],
                                 fields = {"t": "t"}, credentials = ["//auth:a"])],
       present = {"env": {"T": "${t}"}})
"#,
    );
    let d = parse_addr("//derived:d")?;
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    ws.engine
        .acquire_credential(&ws.engine.new_state(), &d, &Chain::root())
        .await?;
    let files = store_files_of(&ws, &d)?;
    assert_eq!(files.len(), 1, "{why:?}: the derived entry is on disk");

    match why {
        SignsInAgain::SignedOut => {
            let rs = ws.engine.new_state();
            ws.engine.logout_sign_in_states(&rs, |_| {}).await?;
            next_invocation(&ws);
            signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
        }
        SignsInAgain::Fails => {
            control.fail_after_choice.store(true, Ordering::SeqCst);
            // `rechoose` skips the re-check, which would find the session
            // valid.
            let rechoose = LoginRequest {
                reauth: false,
                rechoose: true,
            };
            login(&ws, "a", rechoose, &ScriptedTerminal::tty(&["dev"]))
                .await
                .expect_err("fails after the choice");
        }
        SignsInAgain::Lapsed => {
            // `a`'s own entry is gone (expired, or swept) while `d`'s is still
            // on disk. So the re-check acquires `a` from its session, and is
            // not served the entry the first login left.
            let own = store_files_of(&ws, &addr("a"))?;
            assert!(!own.is_empty(), "`a`'s entry is on disk");
            for f in own {
                std::fs::remove_file(&f)?;
            }
            next_invocation(&ws);
            control.lapsed.store(true, Ordering::SeqCst);
            signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
            assert_eq!(
                control.requests.lock().last().map(|r| r.reauth),
                Some(true),
                "the lapsed session is signed in to again, re-authenticating"
            );
        }
    }
    assert!(
        files.iter().all(|f| !f.exists()),
        "{why:?}: the derived entry's file is removed by the login"
    );
    Ok(())
}

#[tokio::test]
async fn a_login_after_a_logout_removes_derived_entries_from_disk() -> anyhow::Result<()> {
    a_plain_login_removes_derived_entries(SignsInAgain::SignedOut).await
}

#[tokio::test]
async fn a_failed_login_removes_derived_entries_from_disk() -> anyhow::Result<()> {
    a_plain_login_removes_derived_entries(SignsInAgain::Fails).await
}

#[tokio::test]
async fn a_login_on_a_lapsed_session_removes_derived_entries_from_disk() -> anyhow::Result<()> {
    a_plain_login_removes_derived_entries(SignsInAgain::Lapsed).await
}

/// A producer target mints a credential from one account of a shared session.
/// The credential is keyed under that account's key, and so under the
/// session's generation. After another account of the session logs out and
/// signs in again, nothing that the old session minted is served.
#[tokio::test]
async fn a_producer_credential_from_a_shared_session_does_not_outlive_it() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(
        &control,
        &[
            ("a", account("111", &["dev"], "")),
            ("b", account("222", &["dev"], "")),
        ],
    );
    ws.write_build_file(
        "kube",
        r#"
target(name = "mint", driver = "bash", cache = False, credentials = ["//auth:b"],
       out = {"credential": "cred.json"},
       run = ["printf '{\"token\":\"kc-%s\",\"expires_in\":3600}' \"$TOKEN_B\" > cred.json"])
target(name = "kcb", driver = "auth.credential", sources = ["//kube:mint"],
       present = {"env": {"KC": "${token}"}})
"#,
    );
    let kcb = parse_addr("//kube:kcb")?;
    for name in ["a", "b"] {
        signed_in(login(&ws, name, PLAIN, &ScriptedTerminal::none()).await?);
    }
    let rs = ws.engine.new_state();
    let first = ws
        .engine
        .acquire_credential(&rs, &kcb, &Chain::root())
        .await?;
    let old = field(&acquire(&ws, "b").await?, "token");
    assert_eq!(field(&first, "token"), format!("kc-{old}"));

    // `heph auth logout //auth:a` removes a's material, and the session it
    // signs in through, which is b's too.
    next_invocation(&ws);
    ws.engine.forget_credential(&addr("a"))?;
    let rs = ws.engine.new_state();
    let spec = Arc::clone(&ws.engine)
        .get_spec(Arc::clone(&rs), &addr("a"))
        .await?;
    let def = parse_for_fetch(&spec)?;
    let state = ws
        .engine
        .source_sign_in(&rs, def.sources.first().expect("source"))
        .await?
        .expect("a sign-in")
        .state;
    assert!(ws.engine.logout_sign_in_state(&rs, &state, || {}).await?);
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);

    // Nobody logged b out, but the session it signed in through is gone. What
    // it minted under that session is not served, and b asks for a sign-in.
    next_invocation(&ws);
    let e = match ws
        .engine
        .acquire_credential(&ws.engine.new_state(), &kcb, &Chain::root())
        .await
    {
        Ok(served) => anyhow::bail!(
            "the old session's material was served: {}",
            field(&served, "token")
        ),
        Err(e) => e,
    };
    assert_eq!(auth_required(&e).addr, addr("b"), "{e:#}");

    signed_in(login(&ws, "b", PLAIN, &ScriptedTerminal::none()).await?);
    next_invocation(&ws);
    let rs = ws.engine.new_state();
    let after = ws
        .engine
        .acquire_credential(&rs, &kcb, &Chain::root())
        .await?;
    let new = field(&acquire(&ws, "b").await?, "token");
    assert_ne!(new, old, "the new session mints a new token");
    assert_eq!(
        field(&after, "token"),
        format!("kc-{new}"),
        "minted again from the new session"
    );
    Ok(())
}

/// A state directory with files but no `generation` counts as signed out, and
/// the next login empties it first.
#[tokio::test]
async fn stateless_resurrection_wiped() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    let dir = state_dir(&ws, "a").await;
    std::fs::remove_file(dir.join("generation"))?;
    std::fs::write(dir.join("home").join("stray"), b"from a CLI refresh")?;
    next_invocation(&ws);
    auth_required(&acquire(&ws, "a").await.expect_err("signed out"));
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    assert!(!dir.join("home").join("stray").exists());
    assert_eq!(field(&acquire(&ws, "a").await?, "token"), "tok-2");
    Ok(())
}

/// A fake vendor CLI: `login` removes `$HOME/expired`, and `acquire` fails
/// while that file exists. Each records its environment and working directory
/// under `$HOME`. Both fail if `AWS_PROFILE` is set, because it must never
/// reach them.
fn fake_cli(ws: &Workspace) -> PathBuf {
    let path = ws.dir.path().join("fake-cli");
    std::fs::write(
        &path,
        r#"#!/bin/sh
[ -n "$AWS_PROFILE" ] && exit 9
mkdir -p "$HOME"
env > "$HOME/$1-env"
pwd > "$HOME/$1-pwd"
case "$1" in
  login) rm -f "$HOME/expired" ;;
  acquire) if [ -f "$HOME/expired" ]; then echo "session expired" >&2; exit 1; fi ;;
esac
exit 0
"#,
    )
    .expect("write the fake CLI");
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

/// When the command of a signed-in source fails, the build hints to sign in.
/// A plain login (no flag) repairs it, because its re-check finds that a
/// sign-in is due.
#[tokio::test]
async fn session_ended_build_hints_login_and_plain_login_repairs() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = Workspace::with_extras(Extras {
        sign_in: Some(Arc::clone(&control)),
        ..Default::default()
    });
    let cli = fake_cli(&ws);
    let source = account(
        "111",
        &["dev"],
        &format!(", \"cli\": {:?}", cli.display().to_string()),
    );
    ws.write_build_file(
        "auth",
        &format!(
            "target(name = \"a\", driver = \"auth.credential\", sources = [{source}],\n\
             present = {{\"env\": {{\"TOKEN\": \"${{token}}\"}}}})\n"
        ),
    );
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    let dir = state_dir(&ws, "a").await;
    // The session ends at the identity provider: the token is still there
    // (the probe applies), but the CLI fails.
    std::fs::write(dir.join("home").join("expired"), b"")?;
    let e = acquire(&ws, "a").await.expect_err("the session ended");
    let failed = hcore::hmemoizer::find::<AcquireFailed>(&e)
        .unwrap_or_else(|| panic!("not AcquireFailed: {e:#}"));
    assert!(failed.sign_in, "{e:#}");
    assert_eq!(
        failed.hint().map(|h| h.text),
        Some("run `heph auth login //auth:a`".to_owned())
    );
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    // The re-check saw the source's command fail: the source is asked to
    // sign in again, not to trust the session it holds.
    let asked: Vec<bool> = control.requests.lock().iter().map(|r| r.reauth).collect();
    assert_eq!(asked, [false, true]);
    next_invocation(&ws);
    acquire(&ws, "a").await?;
    Ok(())
}

/// Login and acquire run the CLI in the same confined environment. Login adds
/// only the display variables, and runs in the state directory.
#[tokio::test]
async fn login_env_matches_acquire_env() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = Workspace::with_extras(Extras {
        sign_in: Some(Arc::clone(&control)),
        ..Default::default()
    });
    let cli = fake_cli(&ws);
    // A variable of this test process that no allowlist names. The declaration
    // passes it through, so it is the only ambient value either command gets.
    let ambient: Vec<String> = std::env::vars()
        .map(|(k, _)| k)
        .filter(|k| k.starts_with("CARGO") || k.starts_with("NEXTEST") || k.starts_with("RUST"))
        .collect();
    let (passed, withheld) = ambient.split_first().expect("a cargo or nextest variable");
    let source = account(
        "111",
        &["dev"],
        &format!(
            ", \"cli\": {:?}, \"pass_env\": [{passed:?}]",
            cli.display().to_string()
        ),
    );
    ws.write_build_file(
        "auth",
        &format!(
            "target(name = \"a\", driver = \"auth.credential\", sources = [{source}],\n\
             present = {{\"env\": {{\"TOKEN\": \"${{token}}\"}}}})\n"
        ),
    );
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    acquire(&ws, "a").await?;
    let dir = state_dir(&ws, "a").await;
    let names = |verb: &str| -> std::collections::BTreeSet<String> {
        std::fs::read_to_string(dir.join("home").join(format!("{verb}-env")))
            .expect("the CLI ran")
            .lines()
            .filter_map(|l| l.split_once('=').map(|(k, _)| k.to_owned()))
            .collect()
    };
    let (login_env, acquire_env) = (names("login"), names("acquire"));
    let shell = ["PWD", "SHLVL", "_", "OLDPWD"];
    let allow = ["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "TERM"];
    let display = [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "BROWSER",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_DATA_DIRS",
        "XDG_CURRENT_DESKTOP",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
    ];
    for (verb, env, extra) in [
        ("acquire", &acquire_env, &[][..]),
        ("login", &login_env, &display[..]),
    ] {
        assert!(env.contains(passed), "{verb}: {passed} passed through");
        for withheld in withheld {
            assert!(!env.contains(withheld), "{verb}: {withheld} leaked");
        }
        for name in env {
            assert!(
                name == passed
                    || shell.contains(&name.as_str())
                    || allow.contains(&name.as_str())
                    || extra.contains(&name.as_str()),
                "{verb}: {name} is not on its allowlist"
            );
        }
    }
    let pwd = std::fs::read_to_string(dir.join("home").join("login-pwd"))?;
    assert_eq!(
        std::fs::canonicalize(pwd.trim())?,
        std::fs::canonicalize(&dir)?,
        "login runs in the state"
    );
    Ok(())
}

/// The tools' `transitive` env reaches the sign-in command as it reaches
/// acquire's. The source's own `env` wins over it: a tool's `HOME` does not
/// replace the fixture's `HOME`.
#[tokio::test]
async fn login_gets_the_tools_transitive_env_like_acquire() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = Workspace::with_extras(Extras {
        sign_in: Some(Arc::clone(&control)),
        ..Default::default()
    });
    ws.write_file(
        "envcli/envcli.sh",
        "#!/bin/sh\nmkdir -p \"$HOME\"\nenv > \"$HOME/$1-env\"\nexit 0\n",
    );
    ws.write_build_file(
        "envcli",
        r#"target(name = "envcli", driver = "bash", out = "envcli",
       transitive = {"env": {"TOOL_K": "from-transitive", "HOME": "/from-transitive"}},
       deps = {"s": "//@heph/fs:file@f=envcli/envcli.sh"},
       run = "cp $SRC_S $OUT && chmod +x $OUT")
"#,
    );
    ws.write_build_file(
        "auth",
        r#"target(name = "a", driver = "auth.credential", sources = [
    {"kind": "fake.account", "tools": ["//envcli:envcli"],
     "config": {"session": "s1", "account": "111", "roles": ["dev"], "cli": "envcli"}},
], present = {"env": {"TOKEN": "${token}"}})
"#,
    );
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    acquire(&ws, "a").await?;
    let dir = state_dir(&ws, "a").await;
    for verb in ["login", "acquire"] {
        let env = std::fs::read_to_string(dir.join("home").join(format!("{verb}-env")))
            .unwrap_or_else(|e| panic!("the {verb} command ran: {e}"));
        let var = |name: &str| {
            env.lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix('='))
                .map(str::to_owned)
        };
        assert_eq!(
            var("TOOL_K").as_deref(),
            Some("from-transitive"),
            "{verb}: the tools' transitive env"
        );
        let home = var("HOME").unwrap_or_else(|| panic!("{verb}: no HOME"));
        assert_eq!(
            std::fs::canonicalize(&home)?,
            std::fs::canonicalize(dir.join("home"))?,
            "{verb}: the source's own HOME wins"
        );
    }
    Ok(())
}

/// The temporary files a login wrote are gone however it ends.
#[tokio::test]
async fn login_tmp_swept_cancelled_mid_role_list() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev", "ops"], ""))]);
    let dir = state_dir(&ws, "a").await;
    let terminal = ScriptedTerminal::tty(&[]);
    let rs = ws.engine.new_state();
    let (outcome, ()) = tokio::join!(login_in(&ws, &rs, "a", PLAIN, &terminal), async {
        terminal.asking.notified().await;
        assert!(dir.join("tmp").join("scratch-token").exists());
        rs.ctoken().cancel();
    });
    let e = outcome.expect_err("cancelled");
    assert!(
        hcore::hmemoizer::find::<hplugin::error::CancelledError>(&e).is_some(),
        "{e:#}"
    );
    assert!(tmp_is_empty(&dir));
    Ok(())
}

#[tokio::test]
async fn login_tmp_swept_list_roles_fails() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    control.fail_after_choice.store(true, Ordering::SeqCst);
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    login(&ws, "a", PLAIN, &ScriptedTerminal::none())
        .await
        .expect_err("the source fails");
    assert!(tmp_is_empty(&state_dir(&ws, "a").await));
    Ok(())
}

#[tokio::test]
async fn login_tmp_swept_stale_tmp_swept_on_next_login() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    let dir = state_dir(&ws, "a").await;
    // What a SIGKILLed login leaves.
    std::fs::create_dir_all(dir.join("tmp"))?;
    std::fs::write(dir.join("tmp").join("stale-token"), b"t")?;
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    *control.hold.lock() = Some(Arc::clone(&hold));
    let terminal = ScriptedTerminal::none();
    let (outcome, stale_during) = tokio::join!(login(&ws, "a", FORCE, &terminal), async {
        control.entered.notified().await;
        let stale = dir.join("tmp").join("stale-token").exists();
        hold.add_permits(1);
        stale
    });
    signed_in(outcome?);
    assert!(!stale_during, "swept before the source ran");
    Ok(())
}

/// A second login on the same state waits, and says so. Cancelling it leaks
/// no lock.
#[tokio::test]
async fn second_login_waits_then_cancel_releases_lock() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    *control.hold.lock() = Some(Arc::clone(&hold));
    let (first_term, second_term) = (ScriptedTerminal::none(), ScriptedTerminal::none());
    let second_rs = ws.engine.new_state();
    let (first, second, ()) = tokio::join!(
        login(&ws, "a", FORCE, &first_term),
        async {
            control.entered.notified().await;
            login_in(&ws, &second_rs, "a", FORCE, &second_term).await
        },
        async {
            tokio::time::timeout(Duration::from_secs(30), async {
                while second_term.notices.lock().is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the second login says it waits");
            second_rs.ctoken().cancel();
            hold.add_permits(1);
        }
    );
    signed_in(first?);
    second.expect_err("cancelled while waiting");
    assert!(
        second_term
            .notices
            .lock()
            .iter()
            .any(|n| n.contains("waiting for another sign-in")),
        "{:?}",
        second_term.notices.lock()
    );
    *control.hold.lock() = None;
    let third = tokio::time::timeout(
        Duration::from_secs(30),
        login(&ws, "a", FORCE, &ScriptedTerminal::none()),
    )
    .await
    .expect("the lock was released");
    signed_in(third?);
    Ok(())
}

/// Two accounts on one session sign in once (one token), and each stores its
/// own role.
#[tokio::test]
async fn concurrent_logins_two_accounts_one_start_url() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(
        &control,
        &[
            ("a", account("111", &["dev", "ops"], "")),
            ("b", account("222", &["dev", "ops"], "")),
        ],
    );
    let (ta, tb) = (
        ScriptedTerminal::tty(&["dev"]),
        ScriptedTerminal::tty(&["ops"]),
    );
    let (a, b) = tokio::join!(login(&ws, "a", PLAIN, &ta), login(&ws, "b", PLAIN, &tb));
    signed_in(a?);
    signed_in(b?);
    next_invocation(&ws);
    let (a, b) = (acquire(&ws, "a").await?, acquire(&ws, "b").await?);
    assert_eq!(field(&a, "token"), field(&b, "token"), "one sign-in");
    assert_eq!(
        (field(&a, "role"), field(&b, "role")),
        ("dev".into(), "ops".into())
    );
    Ok(())
}

/// Accounts `111` (`//auth:a`) and `222` (`//auth:b`) on one session, both
/// signed in with role `dev`. Nothing is held in this process, so `a`'s next
/// plain login re-checks its source (its probe, then its acquire).
async fn two_signed_in_accounts(control: &Arc<Control>) -> anyhow::Result<Workspace> {
    let ws = workspace(
        control,
        &[
            ("a", account("111", &["dev", "ops"], "")),
            ("b", account("222", &["dev", "ops"], "")),
        ],
    );
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::tty(&["dev"])).await?);
    signed_in(login(&ws, "b", PLAIN, &ScriptedTerminal::tty(&["dev"])).await?);
    next_invocation(&ws);
    Ok(ws)
}

/// Runs `//auth:a`'s plain login, and pauses its re-check at each round's
/// probe. In each of the first `bumps` rounds, `//auth:b` completes a sign-in
/// with `bump` before the round goes on. Returns the login's outcome and how
/// many rounds it ran. It has a time limit, so a deadlock fails the test.
async fn a_login_bumped_during_recheck(
    ws: &Workspace,
    control: &Control,
    bump: LoginRequest,
    bumps: usize,
) -> anyhow::Result<(anyhow::Result<SourceLogin>, usize)> {
    let permits = Arc::new(tokio::sync::Semaphore::new(0));
    *control.probe_hold.lock() = Some(("111".to_owned(), Arc::clone(&permits)));
    let terminal = ScriptedTerminal::none();
    let run = async {
        let a = login(ws, "a", PLAIN, &terminal);
        tokio::pin!(a);
        let mut rounds = 0usize;
        loop {
            tokio::select! {
                outcome = &mut a => return anyhow::Ok((outcome, rounds)),
                () = control.probe_entered.notified() => {
                    rounds += 1;
                    if rounds <= bumps {
                        // `a` holds no lock while it re-checks, so `b` can
                        // sign in to the same session.
                        signed_in(login(ws, "b", bump, &ScriptedTerminal::tty(&["dev"])).await?);
                    }
                    permits.add_permits(1);
                }
            }
        }
    };
    let out = tokio::time::timeout(Duration::from_secs(60), run)
        .await
        .map_err(|_e| anyhow::anyhow!("the login or a re-check round hung"))?;
    *control.probe_hold.lock() = None;
    out
}

/// The generation file of `dir`: the session's generation, then scope
/// `111`'s and scope `222`'s.
fn generations(dir: &Path) -> anyhow::Result<[Option<String>; 3]> {
    let file: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("generation"))?)?;
    let text = |v: Option<&serde_json::Value>| v.and_then(|v| v.as_str()).map(str::to_owned);
    let scope = |s: &str| text(file.get("scopes").and_then(|scopes| scopes.get(s)));
    Ok([text(file.get("generation")), scope("111"), scope("222")])
}

/// The re-check runs without the state's lock, so another login can move the
/// session during it and make its answer stale. The re-check then runs again,
/// and the login uses the second answer (the source applies).
#[tokio::test]
async fn a_session_moved_during_the_recheck_runs_it_again() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = two_signed_in_accounts(&control).await?;
    let dir = state_dir(&ws, "a").await;
    let [session, ..] = generations(&dir)?;
    let (outcome, rounds) = a_login_bumped_during_recheck(&ws, &control, FORCE, 1).await?;
    assert!(
        matches!(outcome?, SourceLogin::Applies),
        "the second re-check applies"
    );
    let [session_after, ..] = generations(&dir)?;
    assert_ne!(session_after, session, "b moved the session");
    assert_eq!(rounds, 2, "re-checked once more after the session moved");
    Ok(())
}

/// When another sign-in overtakes the re-check in every round, the login ends
/// after three rounds with the typed `SignInRecheckRaced` and does not loop.
#[tokio::test]
async fn a_recheck_raced_three_times_fails_typed() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = two_signed_in_accounts(&control).await?;
    let (outcome, rounds) = a_login_bumped_during_recheck(&ws, &control, FORCE, 3).await?;
    let Err(e) = outcome else {
        anyhow::bail!("the login ended without the race error after {rounds} rounds");
    };
    let raced = hcore::hmemoizer::find::<SignInRecheckRaced>(&e)
        .ok_or_else(|| anyhow::anyhow!("not a race error: {e:#}"))?;
    assert_eq!((raced.addr.clone(), raced.rounds), (addr("a"), 3));
    assert_eq!(rounds, 3, "three rounds, no fourth");
    Ok(())
}

/// Only this source's generation counts. When another account's login moves
/// its own scope alone (a rechoose), `a`'s answer stays current and there is
/// no second round.
#[tokio::test]
async fn another_accounts_scope_moved_during_the_recheck_is_not_a_race() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = two_signed_in_accounts(&control).await?;
    let dir = state_dir(&ws, "a").await;
    let [session, a_scope, b_scope] = generations(&dir)?;
    let rechoose = LoginRequest {
        reauth: false,
        rechoose: true,
    };
    let (outcome, rounds) = a_login_bumped_during_recheck(&ws, &control, rechoose, 1).await?;
    assert!(matches!(outcome?, SourceLogin::Applies));
    let [session_after, a_after, b_after] = generations(&dir)?;
    assert!(session.is_some() && b_scope.is_some());
    assert_eq!(session_after, session, "the session did not move");
    assert_eq!(a_after, a_scope, "a's scope did not move");
    assert_ne!(b_after, b_scope, "b's scope moved");
    assert_eq!(rounds, 1, "b's scope is not a's: one round");
    Ok(())
}

/// Logout removes the state: the next acquire needs a login.
#[tokio::test]
async fn logout_clears_state() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    let dir = state_dir(&ws, "a").await;
    let rs = ws.engine.new_state();
    let out = ws.engine.logout_sign_in_states(&rs, |_| {}).await?;
    assert_eq!(out.removed, 1);
    assert_eq!(out.root, ws.engine.sign_in_root()?);
    assert!(!dir.exists());
    next_invocation(&ws);
    auth_required(&acquire(&ws, "a").await.expect_err("signed out"));
    Ok(())
}

#[tokio::test]
async fn logout_state_missing_ok() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    let rs = ws.engine.new_state();
    let out = ws.engine.logout_sign_in_states(&rs, |_| {}).await?;
    assert_eq!(out.removed, 0);
    assert_eq!(out.root, ws.engine.sign_in_root()?);
    Ok(())
}

/// Logout waits for a login in progress, then removes what it made.
#[tokio::test]
async fn logout_waits_for_login_lock() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    *control.hold.lock() = Some(Arc::clone(&hold));
    let waited = std::sync::Mutex::new(Vec::new());
    let rs = ws.engine.new_state();
    let terminal = ScriptedTerminal::none();
    let (outcome, logout) = tokio::join!(login(&ws, "a", PLAIN, &terminal), async {
        control.entered.notified().await;
        let logout = ws.engine.logout_sign_in_states(&rs, |digest| {
            waited.lock().expect("not poisoned").push(digest.to_owned());
            hold.add_permits(1);
        });
        logout.await
    });
    signed_in(outcome?);
    assert_eq!(logout?.removed, 1);
    assert_eq!(
        waited.lock().expect("not poisoned").len(),
        1,
        "logout said it waited"
    );
    assert!(!state_dir(&ws, "a").await.exists());
    Ok(())
}

/// A cancel does not stop a state write that is in flight, because the write
/// is a blocking job. So the cancelled login keeps the state's lock until
/// that write has ended. A logout waits for the lock and only then removes
/// the state: nothing the cancelled login writes outlives the logout.
#[tokio::test]
async fn cancelled_login_keeps_the_lock_until_its_write_ends() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    let dir = state_dir(&ws, "a").await;
    // The next write to the state: the forced login's generation bump.
    let pause = write_pause::arm(&dir);
    let terminal = ScriptedTerminal::none();
    let mut running = Box::pin(login(&ws, "a", FORCE, &terminal));
    tokio::select! {
        outcome = &mut running => panic!("the login ended before its first write: {outcome:?}"),
        () = pause.entered.notified() => {}
    }
    drop(running);

    let rs = ws.engine.new_state();
    let mut logout = Box::pin(ws.engine.logout_sign_in_states(&rs, |_| {}));
    let early = tokio::time::timeout(Duration::from_millis(300), &mut logout).await;
    pause.release();
    assert!(
        early.is_err(),
        "the logout went ahead while the cancelled login's write was in flight: {early:?}"
    );
    let out = tokio::time::timeout(Duration::from_secs(30), logout)
        .await
        .expect("the logout ends once the write has")?;
    assert_eq!(out.removed, 1);
    assert!(
        !dir.exists(),
        "the cancelled login's write outlived the logout"
    );
    Ok(())
}

/// The generation is only in the key of a source that signs in itself. The
/// key of a builtin source acquired beside one holds no generation.
#[tokio::test]
async fn builtin_resolution_keys_unchanged() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let exec = r#"heph.auth.exec(["sh", "-c", "printf '{\"t\":\"x\"}'"], fields = {"t": "t"})"#;
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    ws.write_build_file(
        "plain",
        &format!(
            "target(name = \"e\", driver = \"auth.credential\", ttl = \"1h\", sources = [{exec}],\n\
             present = {{\"env\": {{\"T\": \"${{t}}\"}}}})\n"
        ),
    );
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    let e = parse_addr("//plain:e")?;
    let rs = ws.engine.new_state();
    ws.engine
        .acquire_credential(&rs, &addr("a"), &Chain::root())
        .await?;
    let got = ws
        .engine
        .acquire_credential(&rs, &e, &Chain::root())
        .await?;
    let spec = Arc::clone(&ws.engine).get_spec(Arc::clone(&rs), &e).await?;
    let def = parse_for_fetch(&spec)?;
    let config = heph::engine::credential::source_config_key_for_tests(
        def.sources.first().expect("source"),
        ws.dir.path(),
    )?;
    assert_eq!(
        got.key,
        heph::engine::credential_store::resolution_key("//plain:e", &config, &[])
    );
    Ok(())
}

/// The key of a component that signs in is the usual key, plus the session
/// generation of its state and the generation of each declared scope. These
/// go beside the parents' keys.
#[tokio::test]
async fn generic_component_key_folds_the_generation() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    let rs = ws.engine.new_state();
    let got = ws
        .engine
        .acquire_credential(&rs, &addr("a"), &Chain::root())
        .await?;
    let spec = Arc::clone(&ws.engine)
        .get_spec(Arc::clone(&rs), &addr("a"))
        .await?;
    let def = parse_for_fetch(&spec)?;
    let source = def.sources.first().expect("source");
    let config = heph::engine::credential::source_config_key_for_tests(source, ws.dir.path())?;
    let sign_in = ws.engine.source_sign_in(&rs, source).await?;
    let state = sign_in.expect("a sign-in").state;
    let generations = state.generations()?.expect("signed in");
    let account = generations.scopes.get("111").expect("the login moved 111");
    assert_eq!(
        got.key,
        heph::engine::credential_store::resolution_key(
            "//auth:a",
            &config,
            &[format!(
                "sign-in-generation:{};111={account}",
                generations.session
            )]
        )
    );
    Ok(())
}

/// The same login over the plugin interface: the declaration, the prompt, the
/// state calls and the report all cross it.
#[tokio::test]
async fn login_drives_component_source_over_the_protocol() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = Workspace::with_extras(Extras {
        sign_in: Some(Arc::clone(&control)),
        sign_in_link: Link::Protocol,
        ..Default::default()
    });
    ws.write_build_file(
        "auth",
        &format!(
            "target(name = \"a\", driver = \"auth.credential\", sources = [{}],\n\
             present = {{\"env\": {{\"TOKEN\": \"${{token}}\"}}}})\n",
            account("111", &["dev", "ops"], "")
        ),
    );
    auth_required(&acquire(&ws, "a").await.expect_err("signed out"));
    let terminal = ScriptedTerminal::tty(&["2"]);
    let report = signed_in(login(&ws, "a", PLAIN, &terminal).await?);
    let (_, chosen) = report.selections.first().expect("a selection");
    assert_eq!(
        (chosen.value.as_str(), chosen.from),
        ("ops", ChoiceFrom::Prompt)
    );
    let dir = state_dir(&ws, "a").await;
    assert!(dir.join("meta.json").exists());
    assert!(tmp_is_empty(&dir));
    let got = acquire(&ws, "a").await?;
    assert_eq!(
        (field(&got, "token"), field(&got, "role")),
        ("tok-1".into(), "ops".into())
    );
    // A typed refusal crosses back typed: no terminal, two roles.
    let e = login(
        &ws,
        "a",
        LoginRequest {
            reauth: false,
            rechoose: true,
        },
        &ScriptedTerminal::none(),
    )
    .await
    .expect_err("no terminal");
    assert!(
        matches!(
            hcore::hmemoizer::find::<HostRefusal>(&e),
            Some(HostRefusal::ChoiceUnavailable(_))
        ),
        "{e:#}"
    );
    Ok(())
}

/// `heph auth status` and `explain` read the store with `Engine::stored_key`,
/// which is the key acquisition files under. For a source that signs in
/// itself, that key includes the generation. For a source that names such a
/// credential, it includes that credential's key, and so the generation. A
/// target source has no key to give without acquiring.
#[tokio::test]
async fn stored_key_is_the_key_acquisition_files_under() -> anyhow::Result<()> {
    let control = Arc::new(Control::default());
    let ws = workspace(&control, &[("a", account("111", &["dev"], ""))]);
    ws.write_build_file(
        "derived",
        r#"
target(name = "d", driver = "auth.credential", ttl = "1h",
       sources = [heph.auth.exec(["sh", "-c", "printf '{\"t\":\"%s\"}' \"$TOKEN_A\""],
                                 fields = {"t": "t"}, credentials = ["//auth:a"])],
       present = {"env": {"T": "${t}"}})
target(name = "alias", driver = "auth.credential", sources = ["//auth:a"],
       present = {"env": {"ALIAS": "${token}"}})
"#,
    );
    let first_source = |addr: Addr| {
        let ws = &ws;
        async move {
            let rs = ws.engine.new_state();
            let spec = Arc::clone(&ws.engine).get_spec(rs.clone(), &addr).await?;
            let def = parse_for_fetch(&spec)?;
            let source = def.sources.first().cloned().expect("a source");
            ws.engine.stored_key(&rs, &addr, &source).await
        }
    };

    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    let got = acquire(&ws, "a").await?;
    assert_eq!(first_source(addr("a")).await?, Some(got.key.clone()));

    // A new sign-in moves both.
    signed_in(login(&ws, "a", FORCE, &ScriptedTerminal::none()).await?);
    next_invocation(&ws);
    let again = acquire(&ws, "a").await?;
    assert_ne!(again.key, got.key, "the generation moved the key");
    assert_eq!(first_source(addr("a")).await?, Some(again.key));

    // A source that names a credential that signs in itself is keyed under
    // that credential's key, generation included, without acquiring it.
    let derived = parse_addr("//derived:d")?;
    let rs = ws.engine.new_state();
    let d = ws
        .engine
        .acquire_credential(&rs, &derived, &Chain::root())
        .await?;
    assert_eq!(first_source(derived).await?, Some(d.key));
    assert_eq!(
        first_source(parse_addr("//derived:alias")?).await?,
        None,
        "a target source's key folds what acquiring its target yields"
    );
    Ok(())
}
