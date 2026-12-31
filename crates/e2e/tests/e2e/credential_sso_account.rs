//! `heph.aws.sso_account` end to end. The aws plugin's `aws.sso_account`
//! source is served over the plugin interface, as its cdylib serves it. It
//! signs in through `Engine::run_source_login` with a scripted terminal, and
//! runs a fake `aws` CLI from a tool target. The fake implements the three
//! commands the source runs, against files under the `HOME` it is given (the
//! state's `home/`), as the real CLI does.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use crate::credential_sign_in::{
    FORCE, PLAIN, acquire, auth_required, field, login, next_invocation, signed_in, state_dir,
    tmp_is_empty,
};
use heph::engine::credential::AcquireFailed;
use heph::engine::sign_in_fixture::ScriptedTerminal;
use hplugin::credential::source::{ChoiceFrom, HostRefusal, LoginRequest};
use std::path::{Path, PathBuf};

const ACCOUNT: &str = "123456789012";

const RECHOOSE: LoginRequest = LoginRequest {
    reauth: false,
    rechoose: true,
};

/// The fake CLI. `ROLES` is the file `list-account-roles` prints. The token
/// file name is the SHA-1 of the session name `heph`, as the CLI names it.
/// Every call is appended to `$HOME/calls`. The CLI fails on a token in argv,
/// on an `AWS_PROFILE`, and on a config without the session.
const FAKE_AWS: &str = r#"#!/bin/sh
case "$*" in *tok-*) echo "the access token reached argv" >&2; exit 7 ;; esac
[ -n "$AWS_PROFILE" ] && { echo "AWS_PROFILE leaked" >&2; exit 9; }
grep -q '^\[sso-session heph\]$' "$AWS_CONFIG_FILE" || { echo "no session in the config" >&2; exit 8; }
mkdir -p "$HOME"
tok="$HOME/.aws/sso/cache/39f307a29c1bcb154f32e14670a56e0208beefa7.json"
case "$*" in
  "sso login --sso-session heph --use-device-code")
    n=$(( $(cat "$HOME/logins" 2>/dev/null || echo 0) + 1 ))
    echo "$n" > "$HOME/logins"
    rm -f "$HOME/revoked"
    echo "Then enter the code:"; echo; echo "FAKE-CODE"
    mkdir -p "$HOME/.aws/sso/cache"
    printf '{"accessToken":"tok-%s","expiresAt":"2099-01-01T00:00:00Z","refreshToken":"r"}' "$n" > "$tok"
    echo login >> "$HOME/calls" ;;
  "sso list-account-roles --cli-input-json file://"*" --region eu-west-1 --output json")
    input=${4#file://}
    grep -q '"accessToken":"tok-' "$input" || { echo "no token in the input" >&2; exit 6; }
    echo list >> "$HOME/calls"
    cat "ROLES" ;;
  "configure export-credentials --profile heph --format process")
    [ -f "$tok" ] || { echo "Error loading SSO Token" >&2; exit 255; }
    [ -f "$HOME/revoked" ] && { echo "UnauthorizedException: Session token not found or invalid" >&2; exit 255; }
    role=$(sed -n 's/^sso_role_name = //p' "$AWS_CONFIG_FILE")
    echo export >> "$HOME/calls"
    grep -q "\"roleName\": \"$role\"" "ROLES" || { echo "ForbiddenException: No access" >&2; exit 255; }
    mkdir -p "$HOME/.aws/cli/cache"
    echo '{}' > "$HOME/.aws/cli/cache/role-$role.json"
    printf '{"Version":1,"AccessKeyId":"AKIA-%s","SecretAccessKey":"sk","SessionToken":"st-%s","Expiration":"2099-01-01T00:00:00+00:00"}' "$role" "$(cat "$HOME/logins")" ;;
  *) echo "unexpected: $*" >&2; exit 3 ;;
esac
"#;

/// A workspace with the fake CLI as `//tools:aws` and `//auth:a` declared
/// with `heph.aws.sso_account(...)` plus `extra` arguments. Also returns the
/// roles file that `list-account-roles` prints.
fn workspace(roles: &[&str], extra: &str) -> (Workspace, PathBuf) {
    let ws = Workspace::new();
    let roles_file = ws.dir.path().join("roles.json");
    set_roles(&roles_file, roles);
    ws.write_file(
        "tools/aws.sh",
        &FAKE_AWS.replace("ROLES", &roles_file.display().to_string()),
    );
    ws.write_build_file(
        "tools",
        r#"
target(name = "aws", driver = "bash", out = "aws",
       deps = {"s": "//@heph/fs:file@f=tools/aws.sh"},
       run = "cp $SRC_S $OUT && chmod +x $OUT")
"#,
    );
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "a", driver = "auth.credential", sources = [
    heph.aws.sso_account(account_id = "{ACCOUNT}",
        start_url = "https://acme.awsapps.com/start/#/", sso_region = "eu-west-1",
        tools = "//tools:aws"{extra},
        present = {{"env": {{"K": "${{access_key_id}}", "S": "${{session_token}}"}}}}),
])
"#
        ),
    );
    (ws, roles_file)
}

fn set_roles(file: &Path, roles: &[&str]) {
    let list: Vec<String> = roles
        .iter()
        .map(|r| format!(r#"{{"roleName": "{r}", "accountId": "{ACCOUNT}"}}"#))
        .collect();
    std::fs::write(file, format!(r#"{{"roleList": [{}]}}"#, list.join(", "))).expect("roles");
}

/// What the fake CLI was asked, in order.
fn calls(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("home").join("calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// When nobody ever signed in, a build fails with the login hint, not with
/// "no source applies", and runs nothing.
#[tokio::test]
async fn sso_account_signed_out_build_hints_login() -> anyhow::Result<()> {
    let (ws, _) = workspace(&["Dev"], "");
    let e = acquire(&ws, "a").await.expect_err("signed out");
    let auth = auth_required(&e);
    assert_eq!(auth.hint().text, "run `heph auth login //auth:a`");
    assert!(calls(&state_dir(&ws, "a").await).is_empty());
    Ok(())
}

/// The only role is taken without a prompt, and the build gets that role's
/// credentials through the generated config. The token's temporary file is
/// gone.
#[tokio::test]
async fn sso_account_login_picks_the_only_role() -> anyhow::Result<()> {
    let (ws, _) = workspace(&["Dev"], "");
    let terminal = ScriptedTerminal::none();
    let report = signed_in(login(&ws, "a", PLAIN, &terminal).await?);
    assert_eq!(
        report.subject,
        format!("account {ACCOUNT} at https://acme.awsapps.com/start")
    );
    let (id, chosen) = report.selections.first().expect("the role");
    assert_eq!(
        (id.as_str(), chosen.value.as_str(), chosen.from),
        ("role", "Dev", ChoiceFrom::Only)
    );
    assert!(report.refreshable);
    // The token file's `expiresAt` is the expiry of the access token. The
    // file does not say when the session ends.
    assert_eq!(
        report.token_expires.as_deref(),
        Some("2099-01-01T00:00:00+00:00")
    );
    assert_eq!(report.session_expires, None);
    assert!(
        terminal
            .notices
            .lock()
            .iter()
            .any(|n| n.contains("using the only role, Dev")),
        "{:?}",
        terminal.notices.lock()
    );
    let dir = state_dir(&ws, "a").await;
    assert!(tmp_is_empty(&dir), "the token's scratch is removed");
    let got = acquire(&ws, "a").await?;
    assert_eq!(
        (field(&got, "access_key_id"), field(&got, "session_token")),
        ("AKIA-Dev".to_owned(), "st-1".to_owned())
    );
    assert_eq!(calls(&dir), ["login", "list", "export"]);
    // The CLI wrote its caches in the state.
    assert!(dir.join("home/.aws/sso/cache").is_dir());
    // The account is signed in and its role still works, so a plain login has
    // nothing to do.
    assert!(matches!(
        login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?,
        heph::engine::credential::SourceLogin::Applies
    ));
    Ok(())
}

/// A declared role is never listed or asked for.
#[tokio::test]
async fn sso_account_declared_role_never_lists() -> anyhow::Result<()> {
    let (ws, _) = workspace(&["Dev", "Ops"], r#", role = "Ops""#);
    let report = signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    assert_eq!(report.selections[0].1.from, ChoiceFrom::Declared);
    assert_eq!(
        field(&acquire(&ws, "a").await?, "access_key_id"),
        "AKIA-Ops"
    );
    assert_eq!(calls(&state_dir(&ws, "a").await), ["login", "export"]);
    Ok(())
}

/// With several roles and no terminal, the typed refusal names the variable
/// that chooses the role. That name is built from the plugin and the account.
#[tokio::test]
async fn sso_account_no_terminal_names_the_role_variable() -> anyhow::Result<()> {
    let (ws, _) = workspace(&["Dev", "Ops"], "");
    let e = login(&ws, "a", PLAIN, &ScriptedTerminal::none())
        .await
        .expect_err("no terminal");
    let refusal = hcore::hmemoizer::find::<HostRefusal>(&e).expect("the host's refusal");
    let HostRefusal::ChoiceUnavailable(c) = refusal else {
        panic!("not ChoiceUnavailable: {e:#}");
    };
    assert_eq!(c.var, format!("HEPH_AWS_ROLE_{ACCOUNT}"));
    assert_eq!(c.options, ["Dev", "Ops"]);
    assert_eq!(
        c.hint.as_deref(),
        Some("set `role = \"<role>\"` on heph.aws.sso_account(...)")
    );
    assert!(tmp_is_empty(&state_dir(&ws, "a").await));
    Ok(())
}

/// When the account does not grant the stored role any more, the build's
/// export fails. A plain login then drops the stored role and asks again. It
/// signs in again first, because heph cannot tell this CLI failure from a
/// revoked session.
#[tokio::test]
async fn sso_account_stale_stored_role_is_chosen_again() -> anyhow::Result<()> {
    let (ws, roles) = workspace(&["Dev", "Ops"], "");
    let report = signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::tty(&["2"])).await?);
    assert_eq!(report.selections[0].1.value, "Ops");

    set_roles(&roles, &["Admin", "Dev"]);
    next_invocation(&ws);
    let e = acquire(&ws, "a").await.expect_err("the role was removed");
    let msg = format!("{e:#}");
    assert!(msg.contains("heph auth login --rechoose"), "{msg}");
    let terminal = ScriptedTerminal::tty(&["1"]);
    let report = signed_in(login(&ws, "a", PLAIN, &terminal).await?);
    assert_eq!(
        (
            report.selections[0].1.value.as_str(),
            report.selections[0].1.from
        ),
        ("Admin", ChoiceFrom::Prompt)
    );
    assert!(
        terminal
            .notices
            .lock()
            .iter()
            .any(|n| n.contains("the stored role Ops is no longer offered")),
        "{:?}",
        terminal.notices.lock()
    );
    let dir = state_dir(&ws, "a").await;
    assert_eq!(
        calls(&dir),
        // The last four calls: the build's export and login's own check of
        // the source, both refused, then the sign-in and the list.
        ["login", "list", "export", "export", "login", "list"]
    );
    next_invocation(&ws);
    assert_eq!(
        field(&acquire(&ws, "a").await?, "access_key_id"),
        "AKIA-Admin"
    );
    Ok(())
}

/// `--rechoose` asks again without signing in again.
#[tokio::test]
async fn sso_account_rechoose_asks_again_without_signing_in() -> anyhow::Result<()> {
    let (ws, _) = workspace(&["Dev", "Ops"], "");
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::tty(&["1"])).await?);
    let report = signed_in(login(&ws, "a", RECHOOSE, &ScriptedTerminal::tty(&["2"])).await?);
    assert_eq!(
        (
            report.selections[0].1.value.as_str(),
            report.selections[0].1.from
        ),
        ("Ops", ChoiceFrom::Prompt)
    );
    assert_eq!(calls(&state_dir(&ws, "a").await), ["login", "list", "list"]);
    next_invocation(&ws);
    assert_eq!(
        field(&acquire(&ws, "a").await?, "access_key_id"),
        "AKIA-Ops"
    );
    Ok(())
}

/// A login to an account where the user has no role is refused, and nothing
/// is stored.
#[tokio::test]
async fn sso_account_zero_roles_refused() -> anyhow::Result<()> {
    let (ws, _) = workspace(&[], "");
    let e = login(&ws, "a", PLAIN, &ScriptedTerminal::tty(&[]))
        .await
        .expect_err("no role");
    let msg = format!("{e:#}");
    assert!(
        msg.contains(&format!("you have no role in account {ACCOUNT}")),
        "{msg}"
    );
    assert!(!state_dir(&ws, "a").await.join("choices.json").exists());
    Ok(())
}

/// A sign-in (`--force`) clears the CLI's role-credential cache, which is
/// keyed by role and not by person, and the next build gets the new
/// session's credentials.
#[tokio::test]
async fn sso_account_relogin_clears_the_cli_cache() -> anyhow::Result<()> {
    let (ws, _) = workspace(&["Dev"], "");
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    acquire(&ws, "a").await?;
    let dir = state_dir(&ws, "a").await;
    let cached = dir.join("home/.aws/cli/cache/role-Dev.json");
    assert!(cached.exists(), "the CLI cached the role's credentials");
    signed_in(login(&ws, "a", FORCE, &ScriptedTerminal::none()).await?);
    assert!(!cached.exists(), "a sign-in clears the CLI's role cache");
    next_invocation(&ws);
    assert_eq!(field(&acquire(&ws, "a").await?, "session_token"), "st-2");
    Ok(())
}

/// When the session has ended (an expired token the CLI cannot refresh), the
/// build fails with the login hint, and a plain login signs in again.
#[tokio::test]
async fn sso_account_ended_session_hints_login_and_login_repairs() -> anyhow::Result<()> {
    let (ws, _) = workspace(&["Dev"], "");
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    let dir = state_dir(&ws, "a").await;
    std::fs::write(
        dir.join("home/.aws/sso/cache/39f307a29c1bcb154f32e14670a56e0208beefa7.json"),
        r#"{"accessToken":"tok-1","expiresAt":"2001-01-01T00:00:00Z"}"#,
    )?;
    next_invocation(&ws);
    let e = acquire(&ws, "a").await.expect_err("the session ended");
    let msg = format!("{e:#}");
    assert!(
        msg.contains("the SSO access token expired at 2001-01-01"),
        "{msg}"
    );
    let hinted = hcore::hmemoizer::find::<AcquireFailed>(&e)
        .and_then(AcquireFailed::hint)
        .map(|h| h.text)
        .or_else(|| {
            hcore::hmemoizer::find::<heph::engine::credential::AuthRequiredError>(&e)
                .map(|a| a.hint().text)
        });
    assert_eq!(hinted.as_deref(), Some("run `heph auth login //auth:a`"));
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    next_invocation(&ws);
    assert_eq!(field(&acquire(&ws, "a").await?, "session_token"), "st-2");
    Ok(())
}

/// A session can be revoked at the portal while its cached token still looks
/// valid. The build's export then fails, and a plain login (no `--force`)
/// signs in again, once, and does not trust the token.
#[tokio::test]
async fn sso_account_revoked_session_plain_login_signs_in_again() -> anyhow::Result<()> {
    let (ws, _) = workspace(&["Dev"], r#", role = "Dev""#);
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    let dir = state_dir(&ws, "a").await;
    std::fs::write(dir.join("home").join("revoked"), b"")?;
    next_invocation(&ws);
    let e = acquire(&ws, "a")
        .await
        .expect_err("the session was revoked");
    let failed = hcore::hmemoizer::find::<AcquireFailed>(&e)
        .unwrap_or_else(|| panic!("not AcquireFailed: {e:#}"));
    assert!(failed.sign_in, "a sign-in repairs it: {e:#}");
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    assert_eq!(
        calls(&dir),
        ["login", "login"],
        "the failed exports are not recorded; one sign-in each"
    );
    next_invocation(&ws);
    assert_eq!(field(&acquire(&ws, "a").await?, "session_token"), "st-2");
    Ok(())
}

/// Logout removes the state and the CLI's caches in it, so the next build is
/// signed out.
#[tokio::test]
async fn sso_account_logout_signs_out() -> anyhow::Result<()> {
    let (ws, _) = workspace(&["Dev"], "");
    signed_in(login(&ws, "a", PLAIN, &ScriptedTerminal::none()).await?);
    acquire(&ws, "a").await?;
    let dir = state_dir(&ws, "a").await;
    let out = ws
        .engine
        .logout_sign_in_states(&ws.engine.new_state(), |_| {})
        .await?;
    assert_eq!(out.removed, 1);
    assert!(!dir.exists());
    next_invocation(&ws);
    auth_required(&acquire(&ws, "a").await.expect_err("signed out"));
    Ok(())
}
