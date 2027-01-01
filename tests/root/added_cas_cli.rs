//! `HEPH_ADDED_CAS` reaches a run. heph reads the variable when it starts, so
//! only a test that starts the binary can show this. The tests of what each mode
//! does are in `execrunner`'s `machine` and in `crates/e2e`'s `added_cas*`.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Bytes with the shape of a certificate. heph checks nothing else.
const CA: &str =
    "-----BEGIN CERTIFICATE-----\nMBQwEgIBAQYDVR0TAQH/BAUwAwEB/w==\n-----END CERTIFICATE-----\n";

fn run(ws: &Path, mode: &str, flags: &[&str]) -> Output {
    let home = tempfile::tempdir().expect("home");
    let ca = ws.join("ca.pem");
    Command::new(env!("CARGO_BIN_EXE_heph"))
        .args(["run", "//p:t"])
        .args(flags)
        .current_dir(ws)
        .env("HOME", home.path())
        .env("HEPH_CWD", ws)
        .env("HEPH_NO_SESSION", "1")
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .env("HEPH_ADDED_CAS", mode)
        .env("SSL_CERT_FILE", ca)
        .stdin(Stdio::null())
        .output()
        .expect("run heph")
}

fn inspect(ws: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    heph(ws, &[&["inspect", "network"], args].concat(), env)
}

/// The environment of heph has only `env` and what keeps the test on its own.
fn heph(ws: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let home = tempfile::tempdir().expect("home");
    Command::new(env!("CARGO_BIN_EXE_heph"))
        .args(args)
        .current_dir(ws)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("HEPH_CWD", ws)
        .env("HEPH_NO_SESSION", "1")
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .expect("run heph")
}

fn stdout(out: &Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout.clone()).expect("text")
}

fn json(out: &Output) -> serde_json::Value {
    serde_json::from_str(&stdout(out)).expect("JSON")
}

/// The entry of `added` for the CA in `pem`.
fn added(record: &serde_json::Value, pem: &str) -> serde_json::Value {
    use sha2::Digest as _;

    let certs = hexecrunner::machine::certs::parse(pem.as_bytes()).expect("a certificate");
    let sha = hex::encode(sha2::Sha256::digest(&certs[0]));
    let all = record["added"].as_array().expect("a list");
    let ca = all.iter().find(|ca| ca["sha256"] == sha.as_str());
    ca.unwrap_or_else(|| panic!("no {sha} in {record:#}"))
        .clone()
}

/// A plugin that cannot load is often the reason to look at the network.
#[test]
fn an_added_ca_is_listed_also_when_a_plugin_cannot_load() {
    let ca = tls_testkit::Interceptor::start().expect("start");
    let ws = tempfile::tempdir().expect("tempdir");
    let file = ws.path().join("ca.pem");
    std::fs::write(&file, ca.ca_pem()).expect("write");
    let file = file.to_str().expect("path");
    let env = [("SSL_CERT_FILE", file)];
    let config = ws.path().join(".hephconfig");
    std::fs::write(&config, "plugins:\n  - path: ./missing.json\n").expect("write");
    let with_plugins = inspect(ws.path(), &["//p:t"], &env);
    assert!(!with_plugins.status.success(), "the plugin loaded");

    let record = json(&inspect(ws.path(), &["--json"], &env));
    let keys: Vec<_> = record.as_object().expect("an object").keys().collect();
    let mut fields = [
        "target",
        "runner",
        "state",
        "reason",
        "added",
        "looked_in",
        "proxies",
        "bundle",
        "check",
    ];
    fields.sort_unstable();
    let mut keys: Vec<_> = keys.iter().map(|k| k.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(keys, fields);
    assert_eq!(record["state"], "given");
    for none in ["target", "runner", "reason", "check"] {
        assert!(record[none].is_null(), "{none}: {record:#}");
    }
    let entry = added(&record, ca.ca_pem());
    let name = entry["name"].as_str().expect("a name");
    assert!(name.starts_with("heph test interceptor "), "{name}");
    assert_eq!(
        entry["from"],
        serde_json::json!([
            {"kind": "variable", "place": null, "variable": "SSL_CERT_FILE", "path": file}
        ])
    );
    let bundle = record["bundle"].as_str().expect("a bundle");
    let pem = std::fs::read_to_string(bundle).expect("the bundle");
    let last = ca.ca_pem().lines().nth(1).expect("a line");
    assert!(pem.contains(last), "the bundle does not have the CA");

    let text = stdout(&inspect(ws.path(), &[], &env));
    let from = format!("from {file}, which SSL_CERT_FILE names in the environment of heph");
    for part in [name, &from, bundle, "add --check <host>.\n"] {
        assert!(text.contains(part), "no {part:?} in {text}");
    }
}

/// A developer's machine can have added CAs, and heph then lists them.
#[test]
fn a_machine_with_nothing_to_add_shows_where_heph_looked() {
    let ws = tempfile::tempdir().expect("tempdir");
    std::fs::write(ws.path().join(".hephconfig"), "").expect("write");
    let record = json(&inspect(ws.path(), &["--json"], &[]));
    let looked_in = record["looked_in"].as_array().expect("a list");
    assert!(!looked_in.is_empty());
    assert_eq!(record["proxies"], serde_json::json!([]));
    if record["added"].as_array().is_some_and(|a| !a.is_empty()) {
        assert_eq!(record["state"], "given");
        eprintln!("skipping the rest: this machine has added CAs");
        return;
    }
    assert_eq!(record["state"], "nothing_to_add");
    assert!(record["bundle"].is_null());

    let text = stdout(&inspect(ws.path(), &[], &[]));
    for place in looked_in {
        assert!(text.contains(place.as_str().expect("text")), "{text}");
    }
    assert!(text.contains("HEPH_ADDED_CAS=on"), "{text}");

    let on = [("HEPH_ADDED_CAS", "on")];
    let record = json(&inspect(ws.path(), &["--json"], &on));
    assert_eq!(record["state"], "given");
    assert_eq!(record["added"], serde_json::json!([]));
    assert!(record["bundle"].is_string());
}

#[test]
fn off_is_shown_and_a_typo_is_refused() {
    let ws = tempfile::tempdir().expect("tempdir");
    std::fs::write(ws.path().join("ca.pem"), CA).expect("write");
    std::fs::write(ws.path().join(".hephconfig"), "").expect("write");
    let env = |mode| [("HEPH_ADDED_CAS", mode), ("SSL_CERT_FILE", "ca.pem")];

    let record = json(&inspect(ws.path(), &["--json"], &env("off")));
    assert_eq!(record["state"], "off");
    for none in ["added", "looked_in"] {
        assert_eq!(record[none], serde_json::json!([]), "{none}");
    }
    assert!(record["bundle"].is_null());
    let text = stdout(&inspect(ws.path(), &[], &env("off")));
    assert!(text.contains("HEPH_ADDED_CAS is `off`"), "{text}");

    let out = inspect(ws.path(), &[], &env("of"));
    assert!(!out.status.success(), "a mode that heph does not know");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("HEPH_ADDED_CAS is \"of\": it can be `on` or `off`"),
        "{stderr}"
    );
}

/// The report builds the runner, whose environment can name CAs, but not the
/// target.
#[test]
fn a_target_is_reported_with_the_cas_of_its_runner_and_is_not_built() {
    let start = || tls_testkit::Interceptor::start().expect("start");
    let (of_heph, of_runner) = (start(), start());
    let ws = tempfile::tempdir().expect("tempdir");
    let write = |name: &str, text: &str| {
        let path = ws.path().join(name);
        std::fs::write(&path, text).expect("write");
        path.to_str().expect("path").to_string()
    };
    let own = write("own.pem", of_heph.ca_pem());
    let runners = write("runner.pem", of_runner.ca_pem());
    write(
        ".hephconfig",
        "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n",
    );
    std::fs::create_dir(ws.path().join("p")).expect("mkdir");
    let built = ws.path().join("built.txt");
    let config = format!(
        r#"{{"version": 1, "fingerprint": "fp", "runner": "wrap", "config": {{"env": {{"SSL_CERT_FILE": "{runners}"}}}}}}"#
    );
    let build = format!(
        "target(name = \"runner\", driver = \"bash\", out = \"runner.json\", run = '''cat > $OUT <<'JSON'\n{config}\nJSON''')\n\
         target(name = \"t\", driver = \"bash\", out = [], cache = False, runner = \":runner\", run = '''echo > {}''')\n",
        built.display()
    );
    write("p/BUILD", &build);
    let env = [
        ("SSL_CERT_FILE", &*own),
        ("https_proxy", "http://me:s3cret@proxy.corp:3128"),
        ("ALL_PROXY", "http://me:12/s3cret@proxy.corp"),
    ];

    let out = inspect(ws.path(), &["//p:t", "--json"], &env);
    let record = json(&out);
    assert_eq!(record["target"], "//p:t");
    assert_eq!(record["runner"], "//p:runner");
    assert_eq!(record["state"], "given");
    let from = &added(&record, of_runner.ca_pem())["from"];
    assert_eq!(from[0]["kind"], "runner_variable");
    assert_eq!(from[0]["path"], runners.as_str());
    let from = &added(&record, of_heph.ca_pem())["from"];
    assert_eq!(from[0]["kind"], "variable");
    assert_eq!(
        record["proxies"],
        serde_json::json!([
            {"variable": "https_proxy", "url": "http://proxy.corp:3128"},
            {"variable": "ALL_PROXY", "url": null},
        ])
    );

    let of_target = inspect(ws.path(), &["//p:t"], &env);
    let text = stdout(&of_target);
    for part in [
        "Target: //p:t\nRunner: //p:runner\n",
        "names in the environment of the runner\n",
        "  https_proxy: http://proxy.corp:3128\n",
        "  ALL_PROXY: heph cannot read this value\n",
        "heph does not pass them to targets.\n",
        "The driver of a target decides how its commands find the file.\n",
    ] {
        assert!(text.contains(part), "no {part:?} in {text}");
    }
    assert!(!built.exists(), "the report built the target");

    let missing = inspect(ws.path(), &["//p:typo", "--json"], &env);
    assert!(!missing.status.success());
    assert_eq!(missing.stdout, b"null\n");
    let of_machine = inspect(ws.path(), &[], &env);
    assert!(stdout(&of_machine).contains("http://proxy.corp:3128"));
    for out in [out, of_target, missing, of_machine] {
        let all = [out.stdout, out.stderr].concat();
        let all = String::from_utf8_lossy(&all);
        assert!(!all.contains("s3cret"), "a password is shown: {all}");
    }
}

/// Nothing listens on this port, which only root can open.
const NOBODY: &str = "127.0.0.1:1";

/// The `check` object of a `--check --json` that exits with `code`.
fn check_of(out: &Output, code: i32) -> serde_json::Value {
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    let record: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
    record["check"].clone()
}

/// The text of a `--check` that exits 1. The report has the reason, so stderr has
/// no error.
fn failed_text(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("did not succeed"), "{stderr}");
    String::from_utf8(out.stdout.clone()).expect("text")
}

/// Without a target, the check has the CAs that a target without a runner gets. No
/// plugin loads here, because the one in the config is missing.
#[test]
fn a_check_without_a_target_says_what_targets_accept() {
    let start = || tls_testkit::Interceptor::start().expect("start");
    let (corp, other) = (start(), start());
    let ws = tempfile::tempdir().expect("tempdir");
    let write = |name: &str, text: &str| {
        let path = ws.path().join(name);
        std::fs::write(&path, text).expect("write");
        path.to_str().expect("path").to_string()
    };
    write(".hephconfig", "plugins:\n  - path: ./missing.json\n");
    let ca = write("corp.pem", corp.ca_pem());
    let env = [("SSL_CERT_FILE", &*ca)];
    let host = corp.addr().to_string();

    let out = inspect(ws.path(), &["--check", &host, "--json"], &env);
    let check = check_of(&out, 0);
    let mut keys: Vec<_> = check.as_object().expect("an object").keys().collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "ca_file",
            "connected_from",
            "host",
            "lacks_root",
            "not_tested",
            "presented",
            "proxy",
            "reason",
            "result",
            "signed_by",
            "system_trusts",
        ]
    );
    assert_eq!(check["host"], host.as_str());
    assert_eq!(check["connected_from"], "this_machine");
    assert_eq!(check["result"], "verified");
    for none in ["reason", "proxy", "system_trusts"] {
        assert!(check[none].is_null(), "{none}: {check:#}");
    }
    let ca_file = check["ca_file"].as_str().expect("a CA file");
    assert!(ca_file.contains("/machine/"), "{ca_file}");
    let ca_name = format!("heph test interceptor {}", corp.addr().port());
    assert_eq!(check["presented"][0]["issuer"], ca_name.as_str());
    let signed_by = &check["signed_by"];
    assert_eq!(signed_by["name"], ca_name.as_str());
    assert_eq!(signed_by["public"], false);
    assert_eq!(
        signed_by["from"],
        serde_json::json!([
            {"kind": "variable", "place": null, "variable": "SSL_CERT_FILE", "path": ca}
        ])
    );
    let text = stdout(&inspect(ws.path(), &["--check", &host], &env));
    let end = format!("\nResult: Targets accept the certificate of {host}.\n");
    assert!(text.ends_with(&end), "{text}");

    let untrusted = other.addr().to_string();
    let out = inspect(ws.path(), &["--check", &untrusted, "--json"], &env);
    let check = check_of(&out, 1);
    assert_eq!(check["result"], "untrusted");
    assert_eq!(check["reason"], "no CA in the CA file signed it");
    assert!(check["signed_by"].is_null(), "{check:#}");
    let issuer = format!("heph test interceptor {}", other.addr().port());
    assert_eq!(check["presented"][0]["issuer"], issuer.as_str());
    let text = failed_text(&inspect(ws.path(), &["--check", &untrusted], &env));
    let end = format!(
        "\nResult: Targets do not accept the certificate of {untrusted}:\n  \
         no CA in the CA file signed it\n\n\
         Next: get the CA \"{issuer}\" from your admin. Add it to the system's trust store, or \
         set SSL_CERT_FILE to a file with it in the environment of heph.\n"
    );
    assert!(text.ends_with(&end), "{text}");

    let out = inspect(ws.path(), &["--check", NOBODY, "--json"], &env);
    let check = check_of(&out, 1);
    assert_eq!(check["result"], "unreachable");
    assert_eq!(check["presented"], serde_json::json!([]));
    let reason = check["reason"].as_str().expect("a reason");
    assert!(reason.starts_with("connect to 127.0.0.1:1: "), "{reason:?}");

    let bad = inspect(ws.path(), &["--check", "https://a.corp"], &env);
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
}

/// The check connects from the runner of the target and with the target's own
/// variables. It builds no target, and no output shows the password of a proxy.
#[test]
fn a_check_with_a_target_connects_as_the_target_does_and_does_not_run_it() {
    let start = || tls_testkit::Interceptor::start().expect("start");
    let (corp, other) = (start(), start());
    let ws = tempfile::tempdir().expect("tempdir");
    let write = |name: &str, text: &str| {
        let path = ws.path().join(name);
        std::fs::write(&path, text).expect("write");
        path.to_str().expect("path").to_string()
    };
    let own = write("own.pem", other.ca_pem());
    let runners = write("runner.pem", corp.ca_pem());
    // The agent of a session without the bundle does not say its network.
    let launch = write("launch.sh", "rm \"$SSL_CERT_FILE\"\nexec \"$@\"\n");
    write(
        ".hephconfig",
        "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n",
    );
    std::fs::create_dir(ws.path().join("p")).expect("mkdir");
    let built = ws.path().join("built.txt");
    let runner = |name: &str, kind: &str, config: &str| {
        format!(
            "target(name = \"{name}\", driver = \"bash\", out = \"runner.json\", run = '''cat > $OUT <<'JSON'\n\
             {{\"version\": 1, \"fingerprint\": \"fp\", \"runner\": \"{kind}\", \"config\": {config}}}\nJSON''')\n"
        )
    };
    let target = |name: &str, extra: &str| {
        format!(
            "target(name = \"{name}\", driver = \"bash\", out = [], cache = False, run = '''echo > {}''', {extra})\n",
            built.display()
        )
    };
    let through = |proxy: &str| format!(r#"env = {{"HTTPS_PROXY": "{proxy}"}}"#);
    let build = [
        runner(
            "wrap",
            "wrap",
            &format!(r#"{{"env": {{"SSL_CERT_FILE": "{runners}"}}}}"#),
        ),
        runner(
            "session",
            "session",
            &format!(
                r#"{{"launch": ["/bin/sh", "{launch}"], "launch_env": {{"PATH": "/usr/bin:/bin"}}}}"#
            ),
        ),
        target("alone", ""),
        target("wrapped", r#"runner = ":wrap""#),
        target("silent", r#"runner = ":session""#),
        target("proxied", &through("http://me:s3cret@127.0.0.1:1")),
        target("unescaped", &through("http://me:12/s3cret@127.0.0.1:1")),
    ];
    write("p/BUILD", &build.concat());
    let env = [("SSL_CERT_FILE", &*own)];
    let host = corp.addr().to_string();

    let result = |name: &str, code: i32| {
        let addr = format!("//p:{name}");
        let json = inspect(ws.path(), &[&addr, "--check", &host, "--json"], &env);
        let text = inspect(ws.path(), &[&addr, "--check", &host], &env);
        for out in [&json, &text] {
            assert_eq!(out.status.code(), Some(code), "{name}: {out:?}");
            for stream in [&out.stdout, &out.stderr] {
                let shown = String::from_utf8_lossy(stream);
                let secret = shown.contains("s3cret") || shown.contains("me:");
                assert!(!secret, "a password is shown: {shown}");
            }
        }
        let text = String::from_utf8(text.stdout).expect("text");
        let (_, end) = text.split_once("\nResult: ").expect("a result");
        (check_of(&json, code), end.to_string())
    };

    let (check, end) = result("wrapped", 0);
    assert_eq!(check["connected_from"], "runner");
    assert_eq!(check["result"], "verified");
    let from = &check["signed_by"]["from"][0];
    assert_eq!(from["kind"], "runner_variable");
    assert_eq!(from["path"], runners.as_str());
    assert_eq!(
        end,
        format!("The target accepts the certificate of {host}.\n")
    );

    // Only the runner has the CA of this server.
    let (check, end) = result("alone", 1);
    assert_eq!(check["connected_from"], "this_machine");
    assert_eq!(check["result"], "untrusted");
    assert!(end.starts_with("The target does not accept"), "{end}");

    let (check, end) = result("silent", 1);
    assert_eq!(check["connected_from"], "runner");
    assert_eq!(check["result"], "not_run");
    let why = "the runner does not say which network it is on";
    assert_eq!(check["reason"], why);
    assert!(end.ends_with(&format!(":\n  {why}\n")), "{end}");

    let (check, _) = result("proxied", 1);
    assert_eq!(check["proxy"], "http://127.0.0.1:1");
    assert_eq!(check["result"], "unreachable");

    let (check, _) = result("unescaped", 1);
    assert!(check["proxy"].is_null(), "{check:#}");
    assert_eq!(check["result"], "not_run");
    assert!(!built.exists(), "the check ran the target");
}

/// A `group` starts no command, so the check connects as heph's own clients do. They
/// read `SSL_CERT_FILE` on Linux only.
#[test]
fn a_check_of_a_target_without_commands_trusts_what_heph_itself_trusts() {
    let corp = tls_testkit::Interceptor::start().expect("start");
    let ws = tempfile::tempdir().expect("tempdir");
    let write = |name: &str, text: &str| {
        let path = ws.path().join(name);
        std::fs::write(&path, text).expect("write");
        path.to_str().expect("path").to_string()
    };
    write(".hephconfig", "plugins:\n  - builtin: buildfile\n");
    std::fs::create_dir(ws.path().join("p")).expect("mkdir");
    write("p/BUILD", "target(name = \"g\", driver = \"group\")\n");
    let ca = write("corp.pem", corp.ca_pem());
    let env = [("SSL_CERT_FILE", &*ca)];
    let host = corp.addr().to_string();

    let out = inspect(ws.path(), &["//p:g", "--check", &host, "--json"], &env);
    let (code, result) = if cfg!(target_os = "macos") {
        (1, "untrusted")
    } else {
        (0, "verified")
    };
    let check = check_of(&out, code);
    assert_eq!(check["connected_from"], "heph", "{check:#}");
    assert_eq!(check["result"], result, "{check:#}");
}

/// A proxy that opens a connection to `to` for a client that asks for `authority`.
/// It closes any other connection. This returns the proxy's address.
fn forwarder(authority: &'static str, to: SocketAddr) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let addr = listener.local_addr().expect("its port");
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.expect("a connection");
            // The client sends nothing more before the answer, so the reader keeps
            // no bytes of the TLS connection.
            let reader = BufReader::new(client.try_clone().expect("clone"));
            let lines = reader.lines().map_while(Result::ok);
            let asked: Vec<_> = lines.take_while(|line| !line.is_empty()).collect();
            let connect = format!("CONNECT {authority} HTTP/1.1");
            if asked.first() != Some(&connect) {
                continue;
            }
            let mut server = TcpStream::connect(to).expect("connect to the server");
            client.write_all(b"HTTP/1.1 200 OK\r\n\r\n").expect("write");
            let mut answers = server.try_clone().expect("clone");
            let mut back = client.try_clone().expect("clone");
            // Either side can close first, which is not an error here.
            std::thread::spawn(move || std::io::copy(&mut answers, &mut back));
            std::thread::spawn(move || {
                _ = std::io::copy(&mut client, &mut server);
                _ = server.shutdown(Shutdown::Write);
            });
        }
    });
    addr
}

/// Only the proxy that the target declares reaches the server, whose name has no
/// address.
#[test]
fn a_check_goes_through_the_proxy_that_the_target_declares() {
    let corp = tls_testkit::Interceptor::start().expect("start");
    let proxy = forwarder("server.invalid:443", corp.addr());
    let ws = tempfile::tempdir().expect("tempdir");
    let write = |name: &str, text: &str| std::fs::write(ws.path().join(name), text).expect("write");
    write("corp.pem", corp.ca_pem());
    write(
        ".hephconfig",
        "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n",
    );
    std::fs::create_dir(ws.path().join("p")).expect("mkdir");
    let build = format!(
        "target(name = \"direct\", driver = \"bash\", run = \"exit 1\")\n\
         target(name = \"proxied\", driver = \"bash\", run = \"exit 1\", env = {{\"HTTPS_PROXY\": \"http://{proxy}\"}})\n"
    );
    write("p/BUILD", &build);
    let ca = ws.path().join("corp.pem");
    let env = [("SSL_CERT_FILE", ca.to_str().expect("path"))];
    let check = |addr: &str, code: i32| {
        let args = [addr, "--check", "server.invalid", "--json"];
        check_of(&inspect(ws.path(), &args, &env), code)
    };

    let through = check("//p:proxied", 0);
    assert_eq!(through["result"], "verified", "{through:#}");
    assert_eq!(through["proxy"], format!("http://{proxy}"));
    assert_eq!(corp.wait_trusted(1), 1);

    // Some networks give an address for every name, so the result can differ.
    let direct = check("//p:direct", 1);
    assert!(direct["proxy"].is_null(), "{direct:#}");
    assert_eq!(corp.trusted(), 1);
}

/// `--help` has to work where nothing else does. A look would report the missing
/// file, and the mode is one that heph refuses.
#[test]
fn help_does_not_look_for_cas() {
    let ws = tempfile::tempdir().expect("tempdir");
    let env = [("HEPH_ADDED_CAS", "of"), ("SSL_CERT_FILE", "/missing")];
    let out = inspect(ws.path(), &["--help"], &env);
    assert!(stdout(&out).contains("Show the CAs added to this machine"));
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
}

/// The check that heph starts inside a runner sees the environment that the
/// target would: heph does not first put back what a bundle replaced, as it does
/// for its other commands.
#[test]
fn the_hidden_check_trusts_the_bundle_it_is_given() {
    use heph::commands::net_check::{CheckResult, SUBCOMMAND, read_report};
    use sha2::Digest as _;

    let corp = tls_testkit::Interceptor::start().expect("start");
    let home = tempfile::tempdir().expect("tempdir");
    let machine = home.path().join("machine");
    std::fs::create_dir(&machine).expect("mkdir");
    let text = format!(
        "# heph CA bundle {}\n{}",
        r#"{"version":1,"replaced":{"SSL_CERT_FILE":null},"runner_cas":[]}"#,
        corp.ca_pem()
    );
    let name = hex::encode(sha2::Sha256::digest(&text));
    let bundle = machine.join(format!("{name}.pem"));
    std::fs::write(&bundle, text).expect("write");

    let out = Command::new(env!("CARGO_BIN_EXE_heph"))
        .args([SUBCOMMAND, &corp.addr().to_string()])
        .env_clear()
        .env("SSL_CERT_FILE", &bundle)
        .stdin(Stdio::null())
        .output()
        .expect("run heph");
    assert!(out.status.success(), "{out:?}");
    let report = read_report(&String::from_utf8_lossy(&out.stdout)).expect("a report");
    assert_eq!(report.result, CheckResult::Verified, "{report:?}");
    assert_eq!(report.ca_file.as_deref(), bundle.to_str());
}

/// The target names a file of its own, so its command does not get the bundle. The
/// record still says what heph gave to the run.
#[test]
fn run_json_says_what_a_failed_run_was_given() {
    let ws = tempfile::tempdir().expect("tempdir");
    let write = |name: &str, text: &str| std::fs::write(ws.path().join(name), text).expect("write");
    std::fs::create_dir(ws.path().join("p")).expect("mkdir");
    write("ca.pem", CA);
    write(
        ".hephconfig",
        "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n",
    );
    write(
        "p/BUILD",
        "target(name = \"t\", driver = \"bash\", run = \"exit 3\", env = {\"SSL_CERT_FILE\": \"/own.pem\"})\n",
    );
    for (mode, network) in [
        ("on", serde_json::json!({"state": "given"})),
        ("off", serde_json::json!({"state": "off"})),
    ] {
        let out = run(ws.path(), mode, &["--json"]);
        assert_eq!(out.status.code(), Some(1), "{mode}: {out:?}");
        let entries: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
        let entries = entries.as_array().expect("a list");
        let failed = entries.iter().find(|e| e["addr"] == "//p:t");
        let failed = failed.unwrap_or_else(|| panic!("no //p:t in {entries:#?}"));
        assert_eq!(failed["exit_code"], 3, "{mode}: {failed:#}");
        assert_eq!(failed["network"], network, "{mode}");
    }
}

/// A person sees the command that explains the network. A program reads the
/// `network` field, so the JSON `error` does not repeat it.
#[test]
fn a_failed_target_names_the_network_command_in_text_only() {
    let ws = tempfile::tempdir().expect("tempdir");
    let write = |name: &str, text: &str| std::fs::write(ws.path().join(name), text).expect("write");
    std::fs::create_dir(ws.path().join("p")).expect("mkdir");
    write("ca.pem", CA);
    write(
        ".hephconfig",
        "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n",
    );
    write(
        "p/BUILD",
        "target(name = \"t\", driver = \"bash\", run = \"exit 3\")\n",
    );
    let row = "network: the run was given the CAs added to this machine · for a certificate error: \
               heph inspect network //p:t --check <host>";

    let out = run(ws.path(), "on", &[]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(row), "{stderr}");

    let out = run(ws.path(), "on", &["--json"]);
    let entries: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
    let entries = entries.as_array().expect("a list");
    let failed = entries.iter().find(|e| e["addr"] == "//p:t");
    let failed = failed.unwrap_or_else(|| panic!("no //p:t in {entries:#?}"));
    assert_eq!(failed["network"]["state"], "given");
    let error = failed["error"].as_str().expect("an error");
    assert!(!error.contains("network"), "{error}");

    let text = stdout(&heph(ws.path(), &["inspect", "failure", "//p:t"], &[]));
    assert!(text.contains(row), "{text}");
}

/// The target uses `bash`, and fails if it does not get the variable that the
/// options of `exec` name.
#[test]
fn the_variable_turns_the_cas_on_and_off_and_a_typo_is_refused() {
    let ws = tempfile::tempdir().expect("tempdir");
    let write = |name: &str, text: &str| std::fs::write(ws.path().join(name), text).expect("write");
    let got = ws.path().join("got.txt");
    std::fs::create_dir(ws.path().join("p")).expect("mkdir");
    write("ca.pem", CA);
    write(
        ".hephconfig",
        "plugins:\n  - builtin: buildfile\n  - builtin: bash\n  - builtin: exec\n    options:\n      caVariables: [TOOL_CA]\n",
    );
    write(
        "p/BUILD",
        &format!(
            "target(name = \"t\", driver = \"bash\", out = [], cache = False, run = '''echo \"at ${{SSL_CERT_FILE:-none}}\" > {}; [ \"${{TOOL_CA:-}}\" = \"${{SSL_CERT_FILE:-}}\" ]''')\n",
            got.display()
        ),
    );
    for (mode, bundle) in [("on", true), ("off", false), ("", true)] {
        let out = run(ws.path(), mode, &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{mode:?}: {stderr}");
        let text = std::fs::read_to_string(&got).expect("the target ran");
        assert_eq!(text.contains("/machine/"), bundle, "{mode:?}: {text}");
        assert_eq!(text == "at none\n", !bundle, "{mode:?}: {text}");
        std::fs::remove_file(&got).expect("remove");
    }
    let out = run(ws.path(), "of", &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "heph ran with a mode it does not know"
    );
    assert!(
        stderr.contains("HEPH_ADDED_CAS is \"of\": it can be `on` or `off`"),
        "{stderr}"
    );
    assert!(!got.exists());
}
