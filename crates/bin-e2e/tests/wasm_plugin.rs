//! A plugin that is a WebAssembly module, on the host of the plugin `wasm`: the shipped heph and the
//! shipped library, each plugin from a manifest of its own in one `.hephconfig`. What the host makes
//! of a module is in `crates/plugin-wasm-cdylib/tests/wasm.rs`.

mod common;

use anyhow::{Context as _, Result};
use common::{BASE_CONFIG, Dist, Workspace, describe, sha256_file, write_manifest_json};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Output;

/// One function: `greet(name = "you")` gives `hello, you`.
const HELLO: &str = include_str!("../../../plugins/hello_wasm/hello.wat");

/// The guest `greeter` in `dir`: a binary module made of `module`, and the manifest that it is
/// published with. The answer is its entry in `.hephconfig`.
fn guest(dir: &Path, module: &str) -> Result<String> {
    let file = dir.join("greeter.wasm");
    let binary = wat::parse_str(module).context("compile the module")?;
    std::fs::write(&file, binary).context("write the module")?;
    let manifest = dir.join("plugin-greeter.json");
    let sum = sha256_file(&file)?;
    write_manifest_json(
        &manifest,
        &json!({
            "manifest": 1,
            "name": "greeter",
            "version": "0.1.0",
            "host": {"name": "wasm.module", "requires": 1},
            "entries": {"functions": "greeter.wasm"},
            "assets": {"greeter.wasm": [{"url": "greeter.wasm", "checksum": sum}]},
        }),
    )?;
    Ok(format!("  - path: {}\n", manifest.display()))
}

/// A workspace that has the guest, and after it the plugin whose host it runs on.
fn workspace(dist: &Dist, module: &str) -> Workspace {
    let ws = Workspace::new().expect("a workspace");
    let guest = guest(ws.root(), module).expect("the guest");
    let host = dist.plugin_entry(ws.root(), "wasm").expect("the host");
    ws.config(&format!("{BASE_CONFIG}{guest}{host}"))
        .expect("write the config");
    greets(&ws, "you");
    ws
}

/// The target `//app:t`. Its output is the greeting of `name` and a random number, so each build
/// gives another output.
fn greets(ws: &Workspace, name: &str) {
    let build = format!(
        r#"target(
    name = "t",
    driver = "bash",
    out = "o.txt",
    run = "echo '" + heph.greeter.greet(name = "{name}") + "' $RANDOM$RANDOM$RANDOM > o.txt",
)
"#
    );
    ws.write("app/BUILD", &build).expect("write the BUILD file");
}

fn heph(dist: &Dist, ws: &Workspace, args: &[&str]) -> Output {
    ws.run(dist, args).expect("run heph")
}

/// The output of `//app:t`.
fn output(dist: &Dist, ws: &Workspace) -> String {
    let out = heph(dist, ws, &["run", "//app:t", "--cat-out"]);
    assert!(out.status.success(), "{}", describe(&out));
    String::from_utf8(out.stdout).expect("the output is text")
}

#[test]
fn a_wasm_guest_answers_a_build_file() {
    let dist = Dist::locate();
    let ws = workspace(&dist, HELLO);
    let first = output(&dist, &ws);
    assert!(first.starts_with("hello, you "), "{first}");
    assert_eq!(output(&dist, &ws), first, "the second run is a cache hit");

    // The host may also come first, and the target is still a cache hit.
    let host = dist.plugin_entry(ws.root(), "wasm").expect("the host");
    let guest = guest(ws.root(), HELLO).expect("the guest");
    ws.config(&format!("{BASE_CONFIG}{host}{guest}"))
        .expect("write the config");
    assert_eq!(output(&dist, &ws), first, "with the host first");

    greets(&ws, "me");
    let other = output(&dist, &ws);
    assert!(other.starts_with("hello, me "), "{other}");
}

/// `plugins/hello_wasm` as a release has it: packed by the shipped heph.
#[test]
fn the_released_guest_answers() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("a workspace");
    ws.config(BASE_CONFIG).expect("write the config");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/hello_wasm");
    let packed = ws.root().join("packed");
    let [from, to] = [&source, &packed].map(|path| path.to_str().expect("utf-8"));
    let out = heph(&dist, &ws, &["tool", "plugin", "pack", from, "--out", to]);
    assert!(out.status.success(), "{}", describe(&out));

    let host = dist.plugin_entry(ws.root(), "wasm").expect("the host");
    ws.config(&format!(
        "{BASE_CONFIG}  - path: {to}/plugin-hello_wasm.json\n{host}"
    ))
    .expect("write the config");
    let build = r#"target(
    name = "t",
    driver = "bash",
    out = "o.txt",
    run = "echo '" + heph.hello_wasm.greet(name = "you") + "' > o.txt",
)
"#;
    ws.write("app/BUILD", build).expect("write the BUILD file");
    assert_eq!(output(&dist, &ws), "hello, you\n");
}

/// Its new manifest has another checksum, and the function's new value is in the target's key.
#[test]
fn an_edited_wasm_guest_is_seen() {
    let dist = Dist::locate();
    let ws = workspace(&dist, HELLO);
    let first = output(&dist, &ws);
    assert!(first.starts_with("hello, you "), "{first}");

    // The new greeting has the length of the old one, because the module states that length.
    guest(ws.root(), &HELLO.replace("hello, ", "howdy, ")).expect("the edited guest");
    let edited = output(&dist, &ws);
    assert!(edited.starts_with("howdy, you "), "{edited}");
}

#[test]
fn list_shows_the_chain() {
    let dist = Dist::locate();
    let ws = workspace(&dist, HELLO);

    let out = heph(&dist, &ws, &["tool", "plugin", "list"]);
    assert!(out.status.success(), "{}", describe(&out));
    let text = String::from_utf8_lossy(&out.stdout);
    for (plugin, words) in [
        ("wasm ", &["host", "wasm.module"][..]),
        ("greeter ", &["runs", "on", "wasm.module"]),
        ("greeter ", &["function", "heph.greeter.greet"]),
    ] {
        // The lines below the plugin's own are indented.
        let mut lines = text.lines().skip_while(|line| !line.starts_with(plugin));
        lines.next();
        let mut below = lines.take_while(|line| line.starts_with(' '));
        let says = below.any(|line| {
            let line: Vec<&str> = line.split_whitespace().collect();
            line.starts_with(words)
        });
        assert!(says, "{plugin}: {words:?}: {}", describe(&out));
    }

    let out = heph(&dist, &ws, &["tool", "plugin", "list", "--json"]);
    assert!(out.status.success(), "{}", describe(&out));
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).expect("a list");
    let row = |name: &str| rows.iter().find(|row| row["name"] == name).expect("a row");
    let hosts = &row("wasm")["hosts"];
    assert_eq!(hosts.as_array().map(Vec::len), Some(1), "{hosts}");
    assert_eq!(hosts[0]["name"], "wasm.module", "{hosts}");
    let on = &row("greeter")["runs_on"];
    assert_eq!(on.as_array().map(Vec::len), Some(1), "{on}");
    assert_eq!(on[0]["name"], "wasm.module", "{on}");
    assert_eq!(on[0]["plugin"], "wasm", "{on}");
    assert_eq!(on[0]["version"], "e2e", "{on}");
}

#[test]
fn without_the_host_the_message_names_it() {
    let dist = Dist::locate();
    let ws = workspace(&dist, HELLO);
    let alone = guest(ws.root(), HELLO).expect("the guest");
    ws.config(&format!("{BASE_CONFIG}{alone}"))
        .expect("write the config");
    let out = heph(&dist, &ws, &["run", "//app:t"]);
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    for part in [
        "plugin \"greeter\"",
        "entries.functions needs host \"wasm.module\", which is not registered",
        "Add the plugin \"wasm\" to .hephconfig",
    ] {
        assert!(stderr.contains(part), "no {part:?}: {}", describe(&out));
    }
}

/// The error is the guest's, and heph itself ends as after any failed build.
#[test]
fn a_trap_ends_the_build_not_heph() {
    let dist = Dist::locate();
    // The first line of `greet`'s code.
    let first = "(local $out i32)";
    let traps = HELLO.replace(first, &format!("{first} unreachable"));
    assert_ne!(traps, HELLO, "the example has another `greet`");
    let ws = workspace(&dist, &traps);

    let out = heph(&dist, &ws, &["run", "//app:t"]);
    // A process that a signal ends has no exit code.
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    for part in ["plugin \"greeter\"", "wasm.module", "`unreachable`"] {
        assert!(stderr.contains(part), "no {part:?}: {}", describe(&out));
    }
    let last = stderr.lines().rfind(|line| !line.trim().is_empty());
    assert_eq!(last, Some("1 failed: app/BUILD"), "{}", describe(&out));
}
