//! A plugin that loads, but for which this heph lacks a feature, as its user
//! sees it: through the built `heph` binary. `HEPH_PROTOCOL_WITHOUT` makes heph
//! hold the feature back, like a heph from before that feature.
//!
//! The library is `tests/fixture/attached_plugin.rs`, an example of this
//! package. Cargo builds it when all of the package's tests are run, but not
//! for `--test root` alone: `cargo build -p heph --examples` does.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

const OFF: &str = "run.attached";
const EFFECT: &str = "a target cannot be started in the caller's place, with its terminal, \
                      arguments and environment";

/// What cargo built of the example, in `target/<profile>/examples/`. How far
/// above this test that is depends on cargo's version.
fn library() -> PathBuf {
    let name = format!(
        "examples/{}attached_plugin{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    std::env::current_exe()
        .expect("this test's path")
        .ancestors()
        .map(|dir| dir.join(&name))
        .find(|library| library.exists())
        .expect("run `cargo build -p heph --examples` first")
}

/// A workspace with the plugin `acme`, whose driver makes the entrypoint
/// `//:tool`.
struct Ws {
    dir: hcore::fsutil::TempDir,
}

impl Ws {
    fn new() -> Self {
        let ws = Self {
            dir: hcore::fsutil::tempdir().expect("tempdir"),
        };
        let library = library();
        let file = library.file_name().expect("its name");
        std::fs::create_dir_all(ws.root()).expect("mkdir");
        std::fs::copy(&library, ws.root().join(file)).expect("copy the library");
        // What the library says itself, whatever number heph is at.
        let probe = ["tool", "probe-native", "--options", "door: front"];
        let probed = ws.heph("", &[&probe[..], &[&file.to_string_lossy()]].concat());
        let probed: Value = serde_json::from_str(&stdout(&probed)).expect("json");
        let manifest = json!({
            "manifest": 1, "name": "acme", "version": "1.2.3",
            "host": {"name": "core.native", "requires": probed["requires"]},
            "entries": {"drivers": "lib"},
            "assets": {"lib": [{"local": file.to_string_lossy()}]},
        });
        ws.write("plugin.json", &manifest.to_string());
        ws.write(
            ".hephconfig",
            "plugins:\n  - builtin: buildfile\n  - path: plugin.json\n    options:\n      \
             door: front\n",
        );
        ws.write(
            "BUILD",
            "target(name = \"tool\", driver = \"acme.enters\")\n",
        );
        ws
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("ws")
    }

    fn write(&self, path: &str, text: &str) {
        std::fs::write(self.root().join(path), text).expect("write");
    }

    /// heph `without` those features.
    fn heph(&self, without: &str, args: &[&str]) -> Output {
        let mut heph = Command::new(env!("CARGO_BIN_EXE_heph"));
        if !without.is_empty() {
            heph.env("HEPH_PROTOCOL_WITHOUT", without);
        }
        heph.args(args)
            .current_dir(self.root())
            .env("HOME", self.dir.path().join("home"))
            .env("HEPH_CWD", self.root())
            .env("HEPH_NO_SELF_UPDATE", "1")
            .env("HEPH_DISABLE_TELEMETRY", "1")
            .env("HEPH_ADDED_CAS", "off")
            .env("HEPH_NO_SESSION", "1")
            .stdin(Stdio::null())
            .output()
            .expect("run heph")
    }

    fn json(&self, without: &str, args: &[&str]) -> Value {
        serde_json::from_str(&stdout(&self.heph(without, args))).expect("json")
    }

    /// `heph run //:tool`, and the records that it writes to a file.
    fn run(&self, without: &str) -> (Output, Vec<Value>) {
        let at = self.dir.path().join("records.json");
        let to = at.to_string_lossy();
        let out = self.heph(without, &["run", "//:tool", "--json-out", &to]);
        let records = std::fs::read_to_string(&at).expect("the records");
        (out, serde_json::from_str(&records).expect("a list"))
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The stdout of a command that succeeded.
fn stdout(out: &Output) -> String {
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
}

/// `list` and `check` load the plugin with and without the feature, and say the
/// same of it: that nothing is off, or what is off, why, and with what effect.
#[test]
fn list_and_check_say_what_is_off() {
    let ws = Ws::new();
    let off = json!({
        "name": OFF, "side": "heph", "reason": "switch", "upgrade": null,
        "differs_at": null, "effect": EFFECT,
    });
    for (without, status, off) in [("", "ok", json!([])), (OFF, "partial", json!([off]))] {
        let listed = ws.json(without, &["tool", "plugin", "list", "--json"]);
        let rows = listed.as_array().expect("rows");
        let row = rows.iter().find(|r| r["name"] == "acme").expect("a row");
        assert_eq!(row["drivers"], json!(["acme.enters"]));
        let checked = ws.json(without, &["tool", "plugin", "check", "acme", "--json"]);
        for row in [row, &checked] {
            assert_eq!(row["status"], status, "{row}");
            assert_eq!(row["refused"], Value::Null, "{row}");
            assert_eq!(row["hosts"], json!([]), "it provides none: {row}");
            let host = &row["runs_on"][0];
            assert_eq!(host["name"], "core.native", "{row}");
            assert_eq!(host["features"]["off"], off, "{row}");
            let on = host["features"]["on"].as_array().expect("on");
            assert_eq!(on.contains(&json!(OFF)), without.is_empty(), "{row}");
            assert_eq!(host["protocol"]["picked"], host["protocol"]["heph"][1]);
        }

        let line = format!("{OFF}  HEPH_PROTOCOL_WITHOUT holds it back: {EFFECT}; unset it\n");
        for args in [&["list"][..], &["check", "acme"]] {
            let said = stdout(&ws.heph(without, &[&["tool", "plugin"], args].concat()));
            assert!(said.contains(&format!("  {status}, protocol ")), "{said}");
            let lines = usize::from(!without.is_empty());
            assert_eq!(said.matches(&line).count(), lines, "{said}");
        }
    }
}

/// `check` with the plugin's name uses the options that the workspace gives it.
/// `check` with its manifest has no options, and this plugin does not load
/// without them.
#[test]
fn check_by_name_has_the_plugins_options() {
    let ws = Ws::new();
    let said = stdout(&ws.heph("", &["tool", "plugin", "check", "acme"]));
    assert!(said.ends_with("\nloads\n"), "{said}");
    let alone = ws.heph("", &["tool", "plugin", "check", "./plugin.json"]);
    let said = text(&alone.stderr);
    assert_eq!(alone.status.code(), Some(1), "{said}");
    assert!(said.contains("the option `door` is not set"), "{said}");
}

/// The target that needs the feature fails, and its record has the reason in a
/// typed field. It fails when its def is made, before heph knows that it is an
/// entrypoint. So `--json`, which is refused for an entrypoint's run, has the
/// record too.
///
/// The plugin gives the `reason`, and does not know `HEPH_PROTOCOL_WITHOUT`. It
/// sees a heph of its own protocol number without the feature. heph knows the
/// variable, and its text names it.
#[test]
fn a_run_that_needs_what_is_off_is_told_apart() {
    let ws = Ws::new();
    let (out, records) = ws.run("");
    stdout(&out);
    assert_eq!(records[0]["plugin_feature_absent"], Value::Null);

    let (to_file, filed) = ws.run(OFF);
    let piped = ws.heph(OFF, &["run", "//:tool", "--json"]);
    let records = serde_json::from_slice(&piped.stdout).expect("a list");
    for (out, records) in [(&to_file, filed), (&piped, records)] {
        let said = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{said}");
        let [record] = &records[..] else {
            panic!("{records:?}\n{said}");
        };
        assert_eq!(record["addr"], "//:tool");
        assert_eq!(record["outcome"], "failed");
        assert_eq!(record["stage"], "parse");
        let error = record["error"].as_str().expect("an error");
        // Once, and what the plugin says around it after that.
        let lacks = format!(
            "//:tool: plugin \"acme\" 1.2.3: the environment variable HEPH_PROTOCOL_WITHOUT turns \
             off `{OFF}`: {EFFECT}; unset it."
        );
        let want = format!(
            "acme.enters parse: {lacks}: the reply of driver.parse: TargetDef.entrypoint cannot \
             be sent"
        );
        assert_eq!(error, want);
        assert_eq!(said.matches(EFFECT).count(), 1, "{said}");
        assert!(said.contains(&want), "{said}");
        let absent = json!({
            "plugin": "acme", "version": "1.2.3", "host": null, "feature": OFF,
            "reason": "host_lacks_feature", "upgrade": null,
        });
        assert_eq!(record["plugin_feature_absent"], absent, "{record}");
    }
}
