//! The CAs added to a machine, in the cases that need the shipped binary. A
//! session's agent, heph inside heph and a builtin utility are all `heph` itself,
//! and its `main` starts each of them. The other tests are in `crates/e2e` and in
//! `execrunner`. See `docs/EXEC_RUNNERS.md`, "The CAs added to this machine".
//!
//! The tests name their CAs in variables. The machine's own store can add more
//! CAs, so the tests look only for theirs.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

mod common;

use anyhow::{Context as _, Result};
use common::pty::{Ended, Pty};
use common::{BASE_CONFIG, Dist, RUN_DEADLINE, Workspace, describe, wait_output, with_cas};
use std::path::PathBuf;
use std::process::{Output, Stdio};

/// The base64 of bytes with the shape of a CA's certificate. heph checks nothing
/// else.
const CA_1: &str = "MBQwEgIBAQYDVR0TAQH/BAUwAwEB/w==";
const CA_2: &str = "MBQwEgIBAgYDVR0TAQH/BAUwAwEB/w==";

struct World {
    dist: Dist,
    ws: Workspace,
}

impl World {
    /// A workspace with the files `1.pem` and `2.pem`.
    fn new() -> Result<Self> {
        let ws = Workspace::new()?;
        for (name, ca) in [("1.pem", CA_1), ("2.pem", CA_2)] {
            let pem = format!("-----BEGIN CERTIFICATE-----\n{ca}\n-----END CERTIFICATE-----\n");
            ws.write(name, &pem)?;
        }
        let dist = Dist::locate();
        Ok(Self { dist, ws })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.ws.root().join(name)
    }

    /// Run `addr` with a heph whose `SSL_CERT_FILE` names `1.pem`.
    fn run(&self, addr: &str) -> Result<Output> {
        let mut cmd = self.ws.cmd(&self.dist, &["run", addr]);
        with_cas(&mut cmd, &[("SSL_CERT_FILE", &self.path("1.pem"))]);
        let cmd = cmd.stdin(Stdio::null()).stdout(Stdio::piped());
        let child = cmd.stderr(Stdio::piped()).spawn().context("spawn heph")?;
        wait_output(child, RUN_DEADLINE)
    }

    /// Run `addr`, which must succeed, and return the file `name` that it writes.
    fn written(&self, addr: &str, name: &str) -> Result<String> {
        let out = self.run(addr)?;
        assert!(out.status.success(), "{}", describe(&out));
        std::fs::read_to_string(self.path(name)).with_context(|| describe(&out))
    }

    /// A `bash` target `name` that writes the output of `run` to `<name>.txt`,
    /// in the workspace.
    fn target(&self, name: &str, run: &str, extra: &str) -> String {
        let to = self.path(&format!("{name}.txt"));
        format!(
            "target(name = \"{name}\", driver = \"bash\", out = [], run = '''({run}) > {}''', {extra})\n",
            to.display()
        )
    }

    /// A `session` runner target `runner`. Its launch runs `setup` in a shell,
    /// then the agent. `more_env` goes into the JSON of `launch_env`, after `PATH`.
    fn session(&self, setup: &str, more_env: &str) -> Result<String> {
        let script = self.path("launch.sh");
        self.ws
            .write("launch.sh", &format!("{setup}\nexec \"$@\"\n"))?;
        let json = format!(
            r#"{{"version": 1, "fingerprint": "fp", "runner": "session", "config": {{"launch": ["/bin/sh", "{}"], "launch_env": {{"PATH": "/usr/bin:/bin"{more_env}}}}}}}"#,
            script.display()
        );
        Ok(format!(
            "target(name = \"runner\", driver = \"bash\", out = \"runner.json\", run = '''cat > $OUT <<'JSON'\n{json}\nJSON''')\n"
        ))
    }

    /// A command that runs `//p:inner` of the workspace `inner` with this heph,
    /// and then prints what that target wrote.
    fn inner_heph(&self, inner: &Workspace) -> String {
        format!(
            "export HOME={} HEPH_CWD={root} HEPH_NO_SELF_UPDATE=1 HEPH_DISABLE_TELEMETRY=1; \
             cd {root}; {} run //p:inner >&2; /bin/cat inner.txt",
            inner.home().display(),
            self.dist.heph().display(),
            root = inner.root().display(),
        )
    }
}

const SHOW: &str = r#"echo "at ${SSL_CERT_FILE:-none}"; /bin/cat "$SSL_CERT_FILE""#;
const IN_SESSION: &str = r#"runner = "//p:runner""#;

/// The launch gets the bundle, also in place of a file that `launch_env` names.
/// The targets get their own variables, and none that heph gave the launch.
#[test]
fn a_session_has_the_bundle_and_its_targets_do_not_inherit_it() -> Result<()> {
    let w = World::new()?;
    const EXEC: &str = "  - builtin: exec\n";
    let names = "REQUESTS_CA_BUNDLE, CURL_CA_BUNDLE, GIT_SSL_CAINFO";
    let with_names = format!("{EXEC}    options:\n      caVariables: [{names}]\n");
    w.ws.config(&BASE_CONFIG.replace(EXEC, &with_names))?;
    let two = w.path("2.pem").display().to_string();
    let launch = w.path("launch.txt");
    let setup = format!(
        "/bin/cat \"$REQUESTS_CA_BUNDLE\" > {}; export GIT_SSL_CAINFO=/shell.pem",
        launch.display()
    );
    let names =
        r#"echo "$SSL_CERT_FILE|$REQUESTS_CA_BUNDLE|${CURL_CA_BUNDLE:-none}|$GIT_SSL_CAINFO""#;
    let build = [
        w.session(&setup, &format!(r#", "REQUESTS_CA_BUNDLE": "{two}""#))?,
        w.target("plain", SHOW, IN_SESSION),
        // This target chose its list, so its other CA variables are the session's.
        w.target(
            "declares",
            names,
            &format!(r#"env = {{"SSL_CERT_FILE": "/mine"}}, {IN_SESSION}"#),
        ),
    ];
    w.ws.write("p/BUILD", &build.concat())?;

    let plain = w.written("//p:plain", "plain.txt")?;
    assert!(plain.contains("/machine/"), "{plain}");
    let launch = std::fs::read_to_string(launch)?;
    for bundle in [&plain, &launch] {
        assert!(bundle.contains(CA_1) && bundle.contains(CA_2), "{bundle}");
    }
    let declares = w.written("//p:declares", "declares.txt")?;
    assert_eq!(declares.trim(), format!("/mine|{two}|none|/shell.pem"));

    // The CAs are in no key, so the target is cached for a heph that adds none.
    std::fs::remove_file(w.path("plain.txt"))?;
    let off = w.ws.run(&w.dist, &["run", "//p:plain"])?;
    assert!(off.status.success(), "{}", describe(&off));
    assert!(!w.path("plain.txt").exists(), "it ran again");
    Ok(())
}

/// The session's agent starts heph again for the check. That heph connects with the
/// CAs of the session, one of which only the launch names, and the target does not
/// run.
#[test]
fn a_check_in_a_session_connects_with_the_cas_of_the_session() -> Result<()> {
    let w = World::new()?;
    let corp = tls_testkit::Interceptor::start()?;
    w.ws.write("corp.pem", corp.ca_pem())?;
    let setup = format!("export SSL_CERT_FILE={}", w.path("corp.pem").display());
    let build = w.session(&setup, "")? + &w.target("t", "echo ran", IN_SESSION);
    w.ws.write("p/BUILD", &build)?;

    let host = corp.addr().to_string();
    let args = ["inspect", "network", "//p:t", "--check", &host, "--json"];
    let mut cmd = w.ws.cmd(&w.dist, &args);
    with_cas(&mut cmd, &[("SSL_CERT_FILE", &w.path("1.pem"))]);
    let cmd = cmd.stdin(Stdio::null()).stdout(Stdio::piped());
    let child = cmd.stderr(Stdio::piped()).spawn().context("spawn heph")?;
    let out = wait_output(child, RUN_DEADLINE)?;
    let shown = describe(&out);
    assert!(out.status.success(), "{shown}");
    let record: serde_json::Value = serde_json::from_slice(&out.stdout).context("parse JSON")?;
    let check = record.get("check").context("no check")?;
    let is = |field: &str, value: &str| check.get(field).is_some_and(|v| v == value);
    assert!(is("connected_from", "runner"), "{shown}");
    assert!(is("result", "verified"), "{shown}");
    let kind = check.pointer("/signed_by/from/0/kind");
    assert!(kind.is_some_and(|k| k == "runner_variable"), "{shown}");
    assert_eq!(corp.trusted(), 1, "{shown}");
    assert!(!w.path("t.txt").exists(), "the check ran the target");
    Ok(())
}

/// heph hands the session no bundle here, so the agent does not say which CAs it
/// has. The check must still run in the session, whose shell names the CA.
#[test]
fn a_check_in_a_session_connects_from_the_session_with_nothing_to_add() -> Result<()> {
    let w = World::new()?;
    let corp = tls_testkit::Interceptor::start()?;
    w.ws.write("corp.pem", corp.ca_pem())?;
    let setup = format!("export SSL_CERT_FILE={}", w.path("corp.pem").display());
    let build = w.session(&setup, "")? + &w.target("t", "echo ran", IN_SESSION);
    w.ws.write("p/BUILD", &build)?;

    // `Workspace::run` turns the CAs off, so heph has none to add on any machine.
    let host = corp.addr().to_string();
    let args = ["inspect", "network", "//p:t", "--check", &host, "--json"];
    let out = w.ws.run(&w.dist, &args)?;
    let shown = describe(&out);
    assert!(out.status.success(), "{shown}");
    let record: serde_json::Value = serde_json::from_slice(&out.stdout).context("parse JSON")?;
    let field = |path: &str| record.pointer(path).and_then(|v| v.as_str());
    assert_eq!(field("/check/connected_from"), Some("runner"), "{shown}");
    assert_eq!(field("/check/result"), Some("verified"), "{shown}");
    assert_eq!(corp.trusted(), 1, "{shown}");
    assert!(!w.path("t.txt").exists(), "the check ran the target");
    Ok(())
}

/// heph starts a session to learn its CAs. If the session does not start, heph
/// must not start it again for the command.
#[test]
fn a_session_that_fails_to_start_is_launched_once() -> Result<()> {
    let w = World::new()?;
    let starts = w.path("starts.txt");
    let setup = format!("echo start >> {}; exit 3", starts.display());
    let build = w.session(&setup, "")? + &w.target("a", "true", IN_SESSION);
    w.ws.write("p/BUILD", &build)?;
    let out = w.run("//p:a")?;
    assert!(!out.status.success(), "{}", describe(&out));
    let shown = describe(&out);
    assert!(
        shown.contains("exited before it started listening"),
        "{shown}"
    );
    assert_eq!(std::fs::read_to_string(starts)?, "start\n");
    Ok(())
}

/// The shell has the bundle's path in a variable that a target passes on, which is
/// in that target's key. If heph hashed the path, each target would run again there.
#[test]
fn what_is_cached_outside_a_shell_is_cached_inside() -> Result<()> {
    let w = World::new()?;
    let passes = r#"pass_env = ["SSL_CERT_FILE"]"#;
    let build = w.target("passes", SHOW, passes) + &w.target("sh", "true", "cache = False");
    w.ws.write("p/BUILD", &build)?;
    let one = w.path("1.pem").display().to_string();
    let outside = w.written("//p:passes", "passes.txt")?;
    assert!(outside.contains("/machine/"), "{outside}");
    std::fs::remove_file(w.path("passes.txt"))?;

    let nested = w.path("nested.sh");
    let script = format!(
        "echo \"at $SSL_CERT_FILE\" > {told}\n\
         HOME={home} HEPH_CWD={root} HEPH_NO_SELF_UPDATE=1 HEPH_DISABLE_TELEMETRY=1 \
         {heph} run //p:passes 2> {log}\n\
         echo \"exit $?\" >> {told}\n",
        told = w.path("told.txt").display(),
        home = w.ws.home().display(),
        root = w.ws.root().display(),
        heph = w.dist.heph().display(),
        log = w.path("log.txt").display(),
    );
    w.ws.write("nested.sh", &script)?;
    // An empty value turns the CAs on again, like a variable that is not set.
    let env = [("SSL_CERT_FILE", one.as_str()), ("HEPH_ADDED_CAS", "")];
    let mut shell = Pty::spawn(&w.dist, w.ws.root(), &["run", "--shell", "//p:sh"], &env);
    shell.wait_for("Shell mode, to exit", RUN_DEADLINE);
    shell.type_line(&format!("exec /bin/sh {}", nested.display()));
    assert_eq!(shell.wait_exit(RUN_DEADLINE), Ended::Code(0));

    let told = std::fs::read_to_string(w.path("told.txt"))?;
    let log = std::fs::read_to_string(w.path("log.txt"))?;
    assert!(
        told.contains("/machine/"),
        "the shell has no bundle: {told}"
    );
    assert!(told.ends_with("exit 0\n"), "{told}\n{log}");
    assert!(!w.path("passes.txt").exists(), "it ran again: {log}");
    Ok(())
}

/// Reading the store of the system takes time, and `--help` starts no command.
#[test]
fn help_does_not_look_for_cas() -> Result<()> {
    let w = World::new()?;
    w.ws.write("p/BUILD", &w.target("a", "true", ""))?;
    // heph warns about this path when it looks for CAs.
    let folder = w.ws.root();
    for (args, looks) in [(&["--help"][..], false), (&["run", "//p:a"], true)] {
        let mut cmd = w.ws.cmd(&w.dist, args);
        with_cas(&mut cmd, &[("SSL_CERT_FILE", folder)]);
        let cmd = cmd.stdin(Stdio::null()).stdout(Stdio::piped());
        let child = cmd.stderr(Stdio::piped()).spawn().context("spawn heph")?;
        let out = wait_output(child, RUN_DEADLINE)?;
        let shown = describe(&out);
        assert!(out.status.success(), "{shown}");
        assert_eq!(shown.contains("skipped a CA file"), looks, "{shown}");
    }
    Ok(())
}

/// `env` is heph itself. If `main` put the CA variables back before it starts a
/// utility, the program that `env` runs would lose the bundle.
#[test]
fn a_builtin_utility_keeps_the_bundle() -> Result<()> {
    let w = World::new()?;
    let show = w.path("show.sh");
    // heph's `env` is last on the `PATH`. In a session the system's comes first.
    let script = r#"IFS=:
for dir in $PATH; do
  case $dir in /usr/bin|/bin) continue;; esac
  [ ! -x "$dir/env" ] || exec "$dir/env" /bin/sh -c 'echo "at $SSL_CERT_FILE"; /bin/cat "$SSL_CERT_FILE"'
done
exit 9
"#;
    w.ws.write("show.sh", script)?;
    let run = format!("/bin/sh {}", show.display());
    let build = [
        w.session("", "")?,
        w.target("plain", &run, ""),
        w.target("session", &run, IN_SESSION),
    ];
    w.ws.write("p/BUILD", &build.concat())?;
    for name in ["plain", "session"] {
        let got = w.written(&format!("//p:{name}"), &format!("{name}.txt"))?;
        // The file that heph's own variable names has the CA too, so the path counts.
        assert!(
            got.contains("/machine/") && got.contains(CA_1),
            "{name}: {got}"
        );
    }
    Ok(())
}

/// The targets of the inner heph get the CA that a variable names outside, and the
/// CA that only the session has.
#[test]
fn heph_in_a_session_has_the_cas_of_the_session() -> Result<()> {
    let w = World::new()?;
    let inner = Workspace::new()?;
    let show = format!("({SHOW}) > {}", inner.root().join("inner.txt").display());
    let build =
        format!("target(name = \"inner\", driver = \"bash\", out = [], run = '''{show}''')\n");
    inner.write("p/BUILD", &build)?;

    let setup = format!("export SSL_CERT_FILE={}", w.path("2.pem").display());
    let build = w.session(&setup, "")? + &w.target("outer", &w.inner_heph(&inner), IN_SESSION);
    w.ws.write("p/BUILD", &build)?;
    let got = w.written("//p:outer", "outer.txt")?;
    // The inner heph makes its own bundle.
    let home = inner.root().canonicalize()?.display().to_string();
    assert!(
        got.contains(&home) || got.contains(&inner.root().display().to_string()),
        "{got}"
    );
    assert!(got.contains(CA_1) && got.contains(CA_2), "{got}");
    Ok(())
}

/// The outer bundle still has the removed CA, so the inner heph must read the file
/// again.
#[test]
fn a_ca_that_was_removed_is_gone_for_heph_inside_heph() -> Result<()> {
    let w = World::new()?;
    let inner = Workspace::new()?;
    let show = format!("({SHOW}) > {}", inner.root().join("inner.txt").display());
    let build =
        format!("target(name = \"inner\", driver = \"bash\", out = [], run = '''{show}''')\n");
    inner.write("p/BUILD", &build)?;

    let (one, two) = (w.path("1.pem"), w.path("2.pem"));
    let run = format!(
        "/bin/cat \"$SSL_CERT_FILE\" > {}; /bin/cp {} {}; {}",
        w.path("before.txt").display(),
        two.display(),
        one.display(),
        w.inner_heph(&inner)
    );
    w.ws.write("p/BUILD", &w.target("outer", &run, ""))?;
    let got = w.written("//p:outer", "outer.txt")?;
    let before = std::fs::read_to_string(w.path("before.txt"))?;
    assert!(before.contains(CA_1), "{before}");
    assert!(got.contains(CA_2) && !got.contains(CA_1), "{got}");
    Ok(())
}
