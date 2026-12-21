//! `heph auth login` of a `heph.aws.sso_account` credential, as processes:
//! the shipped aws cdylib's source signing in through a fake `aws` CLI, on a
//! real terminal and with none.
//!
//! Here rather than in `crates/e2e` because what these rows prove has no
//! in-process form: the role prompt reads the terminal heph runs on, Ctrl-C
//! there is a signal to the process, the sign-in command's device code goes
//! to heph's own stderr, and the exit codes are the process's. Every screen
//! assertion reads `vt100` cells (`common::pty`).
//!
//! The fake CLI is a POSIX `sh` script declared as a tool target. It
//! implements the three commands the source runs against files under the
//! `HOME` it is given (the sign-in state's `home/`), as the real CLI does.

mod common;

use common::pty::{Ended, Pty};
use common::{BASE_CONFIG, Dist, Workspace, describe, sha256_file, write_manifest};
use std::path::{Path, PathBuf};
use std::time::Duration;

const ACCOUNT: &str = "123456789012";
const DEADLINE: Duration = Duration::from_secs(120);

/// The fake `aws`: `sso login` prints a device code and writes the token
/// where the CLI keeps it (the SHA-1 of the session name `heph`);
/// `list-account-roles` prints three roles; `export-credentials` prints the
/// role's keys.
const FAKE_AWS: &str = r#"#!/bin/sh
mkdir -p "$HOME"
tok="$HOME/.aws/sso/cache/39f307a29c1bcb154f32e14670a56e0208beefa7.json"
case "$*" in
  "sso login --sso-session heph --use-device-code")
    echo "Please visit https://device.sso.eu-west-1.amazonaws.com/"
    echo "Then enter the code:"; echo; echo "FAKE-DEVICE-CODE"
    mkdir -p "$HOME/.aws/sso/cache"
    printf '{"accessToken":"tok","expiresAt":"2099-01-01T00:00:00Z","refreshToken":"r"}' > "$tok" ;;
  "sso list-account-roles --cli-input-json file://"*)
    echo '{"roleList": [{"roleName": "ReadOnly"}, {"roleName": "Admin"}, {"roleName": "Developer"}]}' ;;
  "configure export-credentials --profile heph --format process")
    role=$(sed -n 's/^sso_role_name = //p' "$AWS_CONFIG_FILE")
    printf '{"Version":1,"AccessKeyId":"AKIA-%s","SecretAccessKey":"sk","Expiration":"2099-01-01T00:00:00+00:00"}' "$role" ;;
  *) echo "unexpected: $*" >&2; exit 3 ;;
esac
"#;

/// A workspace configured with the shipped aws cdylib, the fake CLI as
/// `//tools:aws` and `//auth:aws` declared with `heph.aws.sso_account`
/// plus `extra` arguments.
fn workspace(dist: &Dist, extra: &str) -> Workspace {
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("aws");
    assert!(dylib.is_file(), "missing {}", dylib.display());
    let manifest = ws.root().join("heph-aws-plugin.json");
    let sum = sha256_file(&dylib).expect("hash the cdylib");
    write_manifest(&manifest, "aws", &dylib, Some(&sum)).expect("write the manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("config");
    ws.write("tools/aws.sh", FAKE_AWS).expect("fake aws");
    ws.write(
        "tools/BUILD",
        r#"target(name = "aws", driver = "bash", out = "aws",
       deps = {"s": "//@heph/fs:file@f=tools/aws.sh"},
       run = "cp $SRC_S $OUT && chmod +x $OUT")
"#,
    )
    .expect("tools BUILD");
    ws.write(
        "auth/BUILD",
        &format!(
            r#"target(name = "aws", driver = "auth.credential", sources = [
    heph.aws.sso_account(account_id = "{ACCOUNT}",
        start_url = "https://acme.awsapps.com/start", sso_region = "eu-west-1",
        tools = "//tools:aws"{extra}),
])
"#
        ),
    )
    .expect("auth BUILD");
    ws
}

/// The stored choices of every sign-in state under `home`.
fn stored_choices(home: &Path) -> String {
    let root = home.join(".heph").join("auth-state");
    let mut out = String::new();
    for entry in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        let file: PathBuf = entry.path().join("choices.json");
        out.push_str(&std::fs::read_to_string(file).unwrap_or_default());
    }
    out
}

fn home(ws: &Workspace) -> String {
    ws.home().to_string_lossy().into_owned()
}

/// On a terminal: the device code reaches the screen, the role prompt lists
/// the account's roles, a number picks one, it is stored with how to make it
/// permanent, and the terminal is handed back as it was.
#[test]
fn auth_login_picks_role_under_pty() {
    let dist = Dist::locate();
    let ws = workspace(&dist, "");
    let home = home(&ws);
    let mut pty = Pty::spawn(
        &dist,
        ws.root(),
        &["auth", "login", "//auth:aws"],
        &[("HOME", &home)],
    );
    pty.wait_for("FAKE-DEVICE-CODE", DEADLINE);
    pty.wait_for("offers 3 options for role:", DEADLINE);
    pty.wait_for("role (1-3 or a name):", DEADLINE);
    // Sorted: Admin, Developer, ReadOnly.
    pty.send(b"2\n");
    assert_eq!(pty.wait_exit(DEADLINE), Ended::Code(0), "{}", pty.seen());
    let seen = pty.seen();
    assert!(seen.contains("2) Developer"), "{seen}");
    assert!(
        seen.contains(&format!("HEPH_AWS_ROLE_{ACCOUNT}=Developer")),
        "how to make it permanent: {seen}"
    );
    assert!(
        !pty.alternate_screen(),
        "the terminal is back on its screen"
    );
    assert!(pty.cursor_visible(), "the cursor is shown again");
    assert!(
        stored_choices(ws.home()).contains("Developer"),
        "the choice is stored"
    );
    // A build now gets that role's credentials, with no prompt.
    let out = ws
        .run(&dist, &["auth", "login", "--json", "//auth:aws"])
        .expect("login again");
    assert!(out.status.success(), "{}", describe(&out));
}

/// Ctrl-C at the role prompt cancels the login: exit 130, nothing stored,
/// the terminal handed back.
#[test]
fn auth_login_ctrl_c_at_role_prompt_cancels() {
    let dist = Dist::locate();
    let ws = workspace(&dist, "");
    let home = home(&ws);
    let mut pty = Pty::spawn(
        &dist,
        ws.root(),
        &["auth", "login", "//auth:aws"],
        &[("HOME", &home)],
    );
    pty.wait_for("role (1-3 or a name):", DEADLINE);
    pty.send(b"\x03");
    assert_eq!(pty.wait_exit(DEADLINE), Ended::Code(130), "{}", pty.seen());
    assert!(!pty.alternate_screen());
    assert!(pty.cursor_visible());
    assert!(
        !stored_choices(ws.home()).contains("role/"),
        "nothing stored"
    );
}

/// Ctrl-C while the CLI waits at its device code cancels the login: exit
/// 130 (not 1, a failed command), the terminal handed back.
#[test]
fn auth_login_ctrl_c_at_device_code_cancels() {
    let dist = Dist::locate();
    let ws = workspace(&dist, "");
    // A CLI that waits for the human after printing its code.
    ws.write(
        "tools/aws.sh",
        r#"#!/bin/sh
case "$*" in
  "sso login --sso-session heph --use-device-code")
    echo "Then enter the code:"; echo; echo "FAKE-DEVICE-CODE"
    read -r line ;;
  *) echo "unexpected: $*" >&2; exit 3 ;;
esac
"#,
    )
    .expect("fake aws");
    let home = home(&ws);
    let mut pty = Pty::spawn(
        &dist,
        ws.root(),
        &["auth", "login", "//auth:aws"],
        &[("HOME", &home)],
    );
    pty.wait_for("FAKE-DEVICE-CODE", DEADLINE);
    pty.send(b"\x03");
    assert_eq!(pty.wait_exit(DEADLINE), Ended::Code(130), "{}", pty.seen());
    assert!(!pty.alternate_screen());
    assert!(pty.cursor_visible());
}

/// No terminal and three roles: exit 1, naming the roles and the variable;
/// `--json` carries them as fields; the variable then answers it.
#[test]
fn auth_login_no_tty_fails_with_var() {
    let dist = Dist::locate();
    let ws = workspace(&dist, "");
    let out = ws
        .run(&dist, &["auth", "login", "//auth:aws"])
        .expect("login");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    for want in [
        "offers 3 options for role, and heph cannot ask (no terminal)",
        "Admin, Developer, ReadOnly",
        &format!("HEPH_AWS_ROLE_{ACCOUNT}=<role> heph auth login //auth:aws"),
        "set `role = \"<role>\"` on heph.aws.sso_account(...)",
    ] {
        assert!(stderr.contains(want), "{want:?} in {stderr}");
    }

    let out = ws
        .run(&dist, &["auth", "login", "--json", "//auth:aws"])
        .expect("login --json");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    let record = &doc[0];
    assert_eq!(record["outcome"], "choice_unavailable", "{doc:#}");
    let c = &record["choice_unavailable"];
    assert_eq!(c["var"], format!("HEPH_AWS_ROLE_{ACCOUNT}"));
    assert_eq!(c["id"], "role");
    assert_eq!(
        c["options"],
        serde_json::json!(["Admin", "Developer", "ReadOnly"])
    );

    // The variable answers it, at login only, and the answer is stored.
    let out = ws
        .cmd(&dist, &["auth", "login", "--json", "//auth:aws"])
        .env(format!("HEPH_AWS_ROLE_{ACCOUNT}"), "ReadOnly")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("login with the variable");
    assert!(out.status.success(), "{}", describe(&out));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    let selection = &doc[0]["sign_in"]["selections"][0];
    assert_eq!(selection["value"], "ReadOnly", "{doc:#}");
    assert_eq!(selection["from"], "env", "{doc:#}");
    assert!(stored_choices(ws.home()).contains("ReadOnly"));
}

/// No terminal, `--json`: the sign-in command's device code reaches heph's
/// stderr, where whoever runs it reads it, and stdout stays one JSON
/// document.
#[test]
fn auth_login_no_tty_device_code_reaches_stderr() {
    let dist = Dist::locate();
    let ws = workspace(&dist, r#", role = "Admin""#);
    let out = ws
        .run(&dist, &["auth", "login", "--json", "//auth:aws"])
        .expect("login");
    assert!(out.status.success(), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("FAKE-DEVICE-CODE"), "{stderr}");
    assert!(
        stderr.contains("https://device.sso.eu-west-1.amazonaws.com/"),
        "{stderr}"
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {}", describe(&out)));
    assert_eq!(doc[0]["outcome"], "signed_in", "{doc:#}");
    assert_eq!(doc[0]["sign_in"]["selections"][0]["from"], "declared");
}
