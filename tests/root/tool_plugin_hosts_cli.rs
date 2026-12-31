//! A plugin that runs on another plugin's host, through the built `heph` binary: the exit codes of the
//! commands, and that a BUILD file can use the plugin. `tool_plugin_hosts` of `crates/e2e` tests what the
//! commands print.
//!
//! Both plugins are those of `docs/PLUGINS.md`. The host's library is `tests/fixture/text_host.rs`, an
//! example of this package. `cargo test --test root` alone does not build it: run
//! `cargo build -p heph --examples` first.

use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// The library that cargo built from the example.
fn library() -> PathBuf {
    hplugin_runtime::built::example("heph", "text_host").expect("the library")
}

struct Ws(hcore::fsutil::TempDir);

impl Ws {
    /// The plugin `hangs`, and `guest` on its host `host`.
    fn hanging(host: &str) -> Self {
        let ws = Self(hcore::fsutil::tempdir().expect("tempdir"));
        let library = hplugin_runtime::built::example("heph", "hanging_host").expect("the library");
        let requires = hplugin_runtime::load::required(&library).expect("a plugin's library");
        ws.write("guest/lib", "");
        ws.write("hangs/note", "");
        std::fs::copy(&library, ws.root().join("hangs/lib")).expect("copy the library");
        for (name, host, requires, kind) in [
            ("hangs", "core.native", requires.to_json(), "hosts"),
            ("guest", host, json!({}), "functions"),
        ] {
            let manifest = json!({
                "manifest": 1, "name": name, "version": "1.0.0",
                "host": {"name": host, "requires": requires},
                "entries": {kind: "lib"},
                "assets": {"lib": [{"local": "lib"}]},
            });
            ws.write(&format!("{name}/plugin.json"), &manifest.to_string());
        }
        ws.write(
            ".hephconfig",
            "plugins:\n  - path: guest/plugin.json\n  - path: hangs/plugin.json\n",
        );
        ws
    }

    fn new() -> Self {
        let ws = Self(hcore::fsutil::tempdir().expect("tempdir"));
        ws.write("greet/greet.txt", "hello = Hello, world\n");
        ws.write(
            "BUILD",
            "target(name = \"hi\", driver = \"textfile\", text = heph.greet.hello())\n",
        );
        let guest = json!({
            "manifest": 1, "name": "greet", "version": "0.3.0",
            "host": {"name": "text.lines", "requires": 1, "url": "https://h/plugin-text.json"},
            "entries": {"functions": "words"},
            "assets": {"words": [{"local": "greet.txt"}]},
        });
        ws.write("greet/plugin.json", &guest.to_string());
        ws.configure(false);
        let library = library();
        ws.write("text/README", "");
        let file = library.file_name().expect("its name").to_string_lossy();
        std::fs::copy(&library, ws.root().join("text").join(&*file)).expect("copy the library");
        let probed = ws.heph(&["tool", "probe-native", &format!("text/{file}")]);
        let probed: Value = serde_json::from_slice(&probed.stdout).expect("json");
        let host = json!({
            "manifest": 1, "name": "text", "version": "1.0.0",
            "host": {"name": "core.native", "requires": probed["requires"]},
            "entries": {"hosts": "lib"},
            "assets": {"lib": [{"local": file}]},
        });
        ws.write("text/plugin.json", &host.to_string());
        ws
    }

    fn root(&self) -> PathBuf {
        self.0.path().join("ws")
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.root().join(path);
        std::fs::create_dir_all(path.parent().expect("its directory")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    /// Writes `plugins:` with the guest first, then its host's plugin if `host` is true.
    fn configure(&self, host: bool) {
        let host = if host {
            "  - path: text/plugin.json\n"
        } else {
            ""
        };
        let config =
            format!("plugins:\n  - builtin: buildfile\n  - path: greet/plugin.json\n{host}");
        self.write(".hephconfig", &config);
    }

    fn heph(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run heph")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut heph = Command::new(env!("CARGO_BIN_EXE_heph"));
        heph.args(args)
            .current_dir(self.root())
            .env("HOME", self.0.path().join("home"))
            .env("HEPH_CWD", self.root())
            .env("HEPH_NO_SELF_UPDATE", "1")
            .env("HEPH_DISABLE_TELEMETRY", "1")
            .env("HEPH_ADDED_CAS", "off")
            .env("HEPH_NO_SESSION", "1")
            .stdin(Stdio::null());
        heph
    }
}

/// Calls `get` until it has an answer, for at most 30 seconds.
fn within_time<T>(mut get: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let got = get();
        if got.is_some() || Instant::now() > end {
            return got;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Sends `signal` to the process `id`, or to a group if `id` is negative, and returns whether it was
/// delivered. Signal 0 only checks that the process or group exists.
fn signals(id: i32, signal: i32) -> bool {
    // SAFETY: only sends a signal.
    unsafe { libc::kill(id, signal) == 0 }
}

/// Ctrl-C while a guest hangs, either when it is opened or when it is created, ends heph and the
/// process that the guest started.
#[test]
fn ctrl_c_ends_a_heph_whose_guest_hangs() {
    for host in ["hangs.opens", "hangs.creates"] {
        let ws = Ws::hanging(host);
        let mut heph = ws.command(&["run", "//:hi"]);
        // A terminal sends the signal to the whole group, so heph gets its own group.
        heph.process_group(0).stdout(Stdio::null());
        let mut heph = heph.stderr(Stdio::null()).spawn().expect("run heph");
        let group = -i32::try_from(heph.id()).expect("an id");
        let pid = ws.root().join("guest/pid");
        let guest = within_time(|| std::fs::read_to_string(&pid).ok()?.parse::<i32>().ok());
        let hung = guest.is_some() && heph.try_wait().expect("its state").is_none();
        signals(group, libc::SIGINT);
        let ended = within_time(|| heph.try_wait().expect("its state"));
        let gone = guest.map(|guest| within_time(|| (!signals(guest, 0)).then_some(())));
        // Leave nothing, whatever the result.
        signals(group, libc::SIGKILL);
        if let (Some(guest), Some(None)) = (guest, gone) {
            signals(-guest, libc::SIGKILL);
        }
        heph.wait().expect("it ends");
        assert!(hung, "{host}: the guest is started, and hangs");
        let ended = ended.unwrap_or_else(|| panic!("{host}: heph hangs"));
        assert!(!ended.success(), "{host}: {ended}");
        assert_eq!(gone, Some(Some(())), "{host}: the guest's process is left");
    }
}

/// Without the host's plugin, `list` still succeeds, but `check` and a build fail.
#[test]
fn a_guest_needs_its_hosts_plugin() {
    let ws = Ws::new();
    let missing = "needs host \"text.lines\", which is not registered";
    let add = "Add the plugin \"text\" to .hephconfig, before or after this one: heph tool plugin add \
               https://h/plugin-text.json";
    for (host, args, code, stdout, stderr) in [
        (
            false,
            &["tool", "plugin", "list"][..],
            0,
            "  failed     plugin \"greet\"",
            "",
        ),
        (
            false,
            &["tool", "plugin", "check", "greet"],
            1,
            "plugin greet 0.3.0 (",
            add,
        ),
        (false, &["run", "//:hi", "--cat-out"], 1, "", add),
        (
            true,
            &["tool", "plugin", "list"],
            0,
            "  function   heph.greet.hello\n",
            "",
        ),
        (
            true,
            &["tool", "plugin", "check", "greet"],
            0,
            "\nloads\n",
            "",
        ),
        (
            true,
            &["tool", "plugin", "check", "text"],
            0,
            "\nloads\n",
            "",
        ),
        (true, &["run", "//:hi", "--cat-out"], 0, "Hello, world", ""),
    ] {
        ws.configure(host);
        let out = ws.heph(args);
        let said = String::from_utf8_lossy(&out.stdout);
        let failed = String::from_utf8_lossy(&out.stderr);
        println!("$ heph {}\n{said}{failed}", args.join(" "));
        assert_eq!(out.status.code(), Some(code), "{args:?}: {said}{failed}");
        assert!(said.contains(stdout), "{args:?}: {said}");
        assert!(failed.contains(stderr), "{args:?}: {failed}");
        assert_eq!(failed.contains(missing), code == 1, "{args:?}: {failed}");
    }
}
