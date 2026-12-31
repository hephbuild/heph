//! The CAs added to a machine, where it takes the shipped binary to see them: a
//! session's agent, heph inside heph, and a builtin utility are all `heph`
//! itself, dispatched by its `main` (`docs/EXEC_RUNNERS.md`, "The CAs added to
//! this machine"). The rest is in `crates/e2e` and `execrunner`'s unit tests.
//!
//! The CAs come from files that variables name, never from the machine's store,
//! which may have some of its own: the tests look only for theirs.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

mod common;

use anyhow::{Context as _, Result};
use common::{Dist, RUN_DEADLINE, Workspace, describe, wait_output, with_cas};
use std::path::PathBuf;
use std::process::{Output, Stdio};

/// The base64 of something shaped like a CA's certificate: all heph looks at.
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

    /// Run `addr`, by a heph whose `SSL_CERT_FILE` names `1.pem`.
    fn run(&self, addr: &str) -> Result<Output> {
        let mut cmd = self.ws.cmd(&self.dist, &["run", addr]);
        with_cas(&mut cmd, &[("SSL_CERT_FILE", &self.path("1.pem"))]);
        let cmd = cmd.stdin(Stdio::null()).stdout(Stdio::piped());
        let child = cmd.stderr(Stdio::piped()).spawn().context("spawn heph")?;
        wait_output(child, RUN_DEADLINE)
    }

    /// [`run`](Self::run), which succeeds and writes the file `name`.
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

    /// A command that runs `//p:inner` of another workspace with this heph, and
    /// what that target wrote.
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

/// The launch gets the bundle, in place of a file that `launch_env` names too.
/// The targets get theirs, and nothing of the launch's.
#[test]
fn a_session_has_the_bundle_and_its_targets_do_not_inherit_it() -> Result<()> {
    let w = World::new()?;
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
        // heph gives it no other list, so the rest is the session's own.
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

    // Nothing of it is in a key: with the settings off, the target is cached.
    std::fs::remove_file(w.path("plain.txt"))?;
    let off = w.ws.run(&w.dist, &["run", "//p:plain"])?;
    assert!(off.status.success(), "{}", describe(&off));
    assert!(!w.path("plain.txt").exists(), "it ran again");
    Ok(())
}

/// heph starts a session to learn its CAs. One that does not start is not
/// started again for the command.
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

/// `env` is heph itself, whose `main` puts the variables back for another heph.
/// It must not for this.
#[test]
fn a_builtin_utility_keeps_the_bundle() -> Result<()> {
    let w = World::new()?;
    let show = w.path("show.sh");
    // The one of heph is last on the `PATH`, behind the system's in a session.
    let script = r#"IFS=:
for dir in $PATH; do
  case $dir in /usr/bin|/bin) continue;; esac
  [ ! -x "$dir/env" ] || exec "$dir/env" /bin/sh -c '/bin/cat "$SSL_CERT_FILE"'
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
        assert!(got.contains(CA_1), "{name}: {got}");
    }
    Ok(())
}

/// The inner heph has the CA that a variable names outside, and the one that
/// only the session has.
#[test]
fn heph_in_a_session_trusts_what_the_session_does() -> Result<()> {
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
    // Its own bundle, not the outer one.
    let home = inner.root().canonicalize()?.display().to_string();
    assert!(
        got.contains(&home) || got.contains(&inner.root().display().to_string()),
        "{got}"
    );
    assert!(got.contains(CA_1) && got.contains(CA_2), "{got}");
    Ok(())
}

/// The outer bundle still has the CA. The inner heph reads the file again.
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
