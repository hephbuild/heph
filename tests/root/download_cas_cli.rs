//! heph's own downloads trust the CA file that `SSL_CERT_FILE` names. heph reads the
//! variable once for each process, so only a test that starts the binary can show
//! this.

use std::path::Path;
use std::process::{Command, Output, Stdio};
use tls_testkit::Interceptor;

const BODY: &str = "downloaded";

/// A workspace whose target `//p:t` downloads from each of `servers`.
fn workspace(servers: &[&Interceptor]) -> tempfile::TempDir {
    let ws = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        ws.path().join(".hephconfig"),
        "plugins:\n  - builtin: buildfile\n",
    )
    .expect("write");
    std::fs::create_dir(ws.path().join("p")).expect("mkdir");
    let mut build = String::new();
    let mut deps = String::new();
    for (i, server) in servers.iter().enumerate() {
        build += &format!(
            "target(name = \"d{i}\", driver = \"http_fetch\", url = \"https://{}/f{i}\", cache = False)\n",
            server.addr()
        );
        deps += &format!("\":d{i}\", ");
    }
    build += &format!("target(name = \"t\", driver = \"group\", deps = [{deps}])\n");
    std::fs::write(ws.path().join("p/BUILD"), build).expect("write");
    ws
}

/// The environment of heph has only `env` and what keeps the test on its own.
fn download(ws: &Path, env: &[(&str, &Path)]) -> Output {
    let home = tempfile::tempdir().expect("home");
    Command::new(env!("CARGO_BIN_EXE_heph"))
        .args(["run", "//p:t"])
        .current_dir(ws)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("HEPH_CWD", ws)
        .env("HEPH_NO_SESSION", "1")
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        // It is about the commands of targets, and not about these downloads.
        .env("HEPH_ADDED_CAS", "off")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .expect("run heph")
}

#[test]
fn a_download_trusts_a_ca_that_only_a_variable_names() {
    let server = Interceptor::start_http(BODY).expect("start");
    let ws = workspace(&[&server]);
    let ca = ws.path().join("ca.pem");
    std::fs::write(&ca, server.ca_pem()).expect("write");

    let out = download(ws.path(), &[("SSL_CERT_FILE", &ca)]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(server.trusted(), 1, "{stderr}");
}

#[test]
fn a_broken_ca_file_gives_one_warning_for_all_downloads() {
    let (one, other) = (
        Interceptor::start_http(BODY).expect("start"),
        Interceptor::start_http(BODY).expect("start"),
    );
    let ws = workspace(&[&one, &other]);
    let broken = ws.path().join("broken.pem");
    std::fs::write(&broken, "no certificate").expect("write");

    let out = download(ws.path(), &[("SSL_CERT_FILE", &broken)]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    let warnings = stderr.matches("skipped a CA file").count();
    assert_eq!(warnings, 1, "{stderr}");
}

#[test]
fn without_a_variable_a_download_from_an_unknown_ca_fails_and_names_the_check_to_run() {
    let server = Interceptor::start_http(BODY).expect("start");
    let ws = workspace(&[&server]);
    let out = download(ws.path(), &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let addr = server.addr();
    for part in [
        format!("heph does not trust the certificate of {addr}, or of a server"),
        format!("`heph inspect network //p:d0 --check {addr}`"),
    ] {
        assert!(stderr.contains(&part), "no {part:?} in {stderr}");
    }
    assert_eq!(server.trusted(), 0);
}
