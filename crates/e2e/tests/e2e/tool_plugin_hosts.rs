//! What `heph tool plugin list|check|add`, `inspect hashin` and a failed run say of a plugin that runs on
//! another plugin's host, and of that host.
//!
//! The host's plugin, `files`, is a real library: the example `every_host` of the crate `engine`. Cargo
//! builds it when all tests of that crate are run too, and `cargo build -p engine --examples` does. The
//! guest is called `every`.

use crate::common::drain;
use crate::plugin_cli::{Ws, sum};
use crate::plugin_files::server::{self, Resp};
use heph::commands::errors::ReportContext;
use heph::commands::tool::plugin::{add, check, list, pack};
use heph::engine::plugin_host::{ComponentKind, HostDef, HostedSource, PluginHost};
use heph::engine::plugin_manifest::Platform;
use heph::engine::plugin_pack::{DirEncoding, PackOptions};
use heph::engine::{Engine, OutputMatcher, PluginInit, PluginLoad, PluginParts, ResultOptions};
use heph::htaddr::parse_addr;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

/// What cargo built of the host's library.
fn library() -> PathBuf {
    hplugin_runtime::built::example("engine", "every_host").expect("the library")
}

/// The address that a manifest can give for its host's plugin, with secrets.
const URL: &str = "https://me:hunter2@h/plugin-files.json?token=hunter2";

/// A workspace with the plugins `files` and `every`. A test chooses which of them are in `plugins:`.
struct Hosted(Ws);

impl Hosted {
    fn new() -> Self {
        let ws = Ws::new(&[
            ("files/note", "a note"),
            ("every/note", "a note"),
            ("every/code", "one"),
        ]);
        let hosted = Self(ws);
        let library = library();
        let file = library.file_name().expect("its name").to_string_lossy();
        std::fs::copy(&library, hosted.0.root.join("files").join(&*file)).expect("copy it");
        let requires = hplugin_runtime::load::required(&library).expect("a plugin's library");
        let host = json!({
            "manifest": 1, "name": "files", "version": "1.0.0",
            "description": "Runs plugins that are files",
            "host": {"name": "core.native", "requires": requires.to_json()},
            "entries": {"hosts": "lib"},
            "assets": {"lib": [{"local": file}]},
        });
        hosted.0.write("files/plugin.json", &host.to_string());
        hosted.write_guest(&hosted.guest());
        hosted
    }

    /// The manifest of `every`.
    fn guest(&self) -> Value {
        json!({
            "manifest": 1, "name": "every", "version": "0.3.0",
            "description": "Says it",
            "host": {"name": "files.here", "requires": 1},
            "entries": {"drivers": "code", "functions": "code"},
            "assets": {"code": [{"local": "code"}], "note": [{"local": "note"}]},
        })
    }

    fn write_guest(&self, manifest: &Value) {
        self.0.write("every/plugin.json", &manifest.to_string());
    }

    /// Writes `plugins:` with the guest first and its host's plugin after it. `guest` and `host` say which
    /// of the two are there.
    fn configure(&self, guest: bool, host: bool) {
        let mut config =
            "telemetry:\n  enabled: false\nplugins:\n  - builtin: buildfile\n".to_owned();
        if guest {
            let ran = self.0.root.join("ran");
            config += "  - path: every/plugin.json\n    options:\n";
            config += &format!("      ran: {}\n", ran.display());
        }
        if host {
            config += "  - path: files/plugin.json\n";
        }
        self.0.write(".hephconfig", &config);
    }

    /// What `list` shows of `plugin`: its row, and its lines. A plugin that fails is no error.
    fn listed(&self, plugin: &str) -> (Value, Vec<String>) {
        let engine = self.0.engine_with(Engine::leave_out_failed_plugins);
        let engine = engine.expect("a listing");
        let rows = list::rows(&engine);
        let text = list::render_text(&rows);
        let head = |line: &&String| line.starts_with(&format!("{plugin}  "));
        let from = text.iter().skip_while(|line| !head(line));
        let mut lines: Vec<_> = from.take(1).cloned().collect();
        let after = text.iter().skip_while(|line| !head(line)).skip(1);
        lines.extend(after.take_while(|line| line.starts_with(' ')).cloned());
        let rows = serde_json::to_value(&rows).expect("rows");
        let mut rows = rows.as_array().expect("rows").iter();
        let row = rows.find(|row| row["name"] == plugin).expect("its row");
        (row.clone(), self.shown(lines))
    }

    /// What `check` shows of `plugin`: the report, its lines, and why it exits 1.
    async fn checked(&self, plugin: &str) -> (Value, Vec<String>, Option<String>) {
        let load = PluginLoad::new(&self.0.store(), Platform::host());
        let checked = check::check(plugin, &load, Some(&self.0.root)).await;
        let checked = checked.expect("a manifest that can be read");
        let why = (checked.failure.as_ref()).map(|why| self.short(&format!("{why:#}")));
        let report = serde_json::to_value(&checked.report).expect("a report");
        (report, self.shown(check::render_text(&checked)), why)
    }

    /// Runs `add` for the guest that `manifest` describes. A server publishes the manifest and its files.
    async fn added(&self, manifest: &Value) -> (server::Server, anyhow::Result<add::Added>) {
        let mut manifest = manifest.clone();
        let asset = |url: &str, bytes: &[u8]| json!([{"url": url, "checksum": sum(bytes)}]);
        let assets = json!({"code": asset("code", b"one"), "note": asset("note", b"a note")});
        let fields = manifest.as_object_mut().expect("a manifest");
        fields.insert("assets".to_owned(), assets);
        let body = Resp::Body(manifest.to_string().into_bytes());
        let served = server::serve(vec![("/plugin-every.json", vec![body])]);
        let url = served.url("/plugin-every.json");
        // The other plugins of the workspace, as the command loads them.
        let engine = self.0.engine_with(Engine::leave_out_refused_plugins);
        let added = add::add(&engine.expect("an engine"), &self.0.root, &url).await;
        (served, added)
    }

    fn shown(&self, lines: Vec<String>) -> Vec<String> {
        lines.iter().map(|line| self.short(line)).collect()
    }

    /// `text` without the parts that depend on the machine, the run or heph's newest protocol number.
    fn short(&self, text: &str) -> String {
        let library = library();
        let file = library.file_name().expect("its name").to_string_lossy();
        let root = format!("{}/", self.0.root.display());
        let heph = hplugin_abi::protocol::heph_hello("heph").expect("its hello");
        let newest = format!("ok, protocol {}", heph.max);
        let text = text.replace(&newest, "ok, protocol <newest>");
        text.replace(&root, "").replace(&*file, "<lib>")
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.0.root.join(".hephconfig")).expect("the config")
    }
}

/// Pins all that each command says of a guest and of its host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guest_and_its_host_are_shown() {
    let ws = Hosted::new();
    ws.configure(true, true);

    let (row, text) = ws.listed("every");
    let want = [
        "every  0.3.0",
        "  Says it",
        "  manifest   every/plugin.json, local (live)",
        "  code       code  local (live)",
        "  runs on    files.here (plugin \"files\" 1.0.0)  requires 1",
        "  status     ok, protocol <newest>",
        "  driver     every.also_makes",
        "  driver     every.makes",
        "  driver     every.tells",
        "  function   heph.every.says",
        "  asset      note  note  local (live)",
    ];
    assert_eq!(text, want);
    let runs_on = |row: &Value| {
        let mut on = row["runs_on"].clone();
        for host in on.as_array_mut().expect("hosts") {
            let host = host.as_object_mut().expect("a host");
            assert!(host.remove("protocol").is_some() && host.remove("features").is_some());
        }
        on
    };
    let on_files = json!([{
        "name": "files.here", "plugin": "files", "version": "1.0.0", "requires": 1,
        "kinds": ["drivers", "functions"],
    }]);
    assert_eq!(runs_on(&row), on_files);
    assert_eq!(row["description"], "Says it");
    assert_eq!(row["hosts"], json!([]));

    let (row, text) = ws.listed("files");
    let provided = json!([{"name": "files.here"}]);
    assert_eq!(row["hosts"], provided);
    let core = &row["runs_on"][0];
    let core = (&core["name"], &core["plugin"], &core["version"]);
    assert_eq!(core, (&json!("core.native"), &Value::Null, &Value::Null));
    assert_eq!(text.last().expect("lines"), "  host       files.here");

    let (report, text, why) = ws.checked("every").await;
    assert_eq!(why, None);
    let want = [
        "plugin every 0.3.0 (every/plugin.json)",
        "  Says it",
        "  code  code  local (live)",
        "  runs on  files.here (plugin \"files\" 1.0.0)  requires 1",
        "  status  ok, protocol <newest>",
        "  asset  note  note  local (live)",
        "loads",
    ];
    assert_eq!(text, want);
    assert_eq!(runs_on(&report), on_files);
    assert_eq!(report["description"], "Says it");

    let (report, text, why) = ws.checked("files").await;
    assert_eq!(why, None);
    let want = [
        "plugin files 1.0.0 (files/plugin.json)",
        "  Runs plugins that are files",
        "  code  <lib>  local (live)",
        "  status  ok, protocol <newest>",
        "  host  files.here",
        "    runs  providers, drivers, functions",
        "    accepts  level 1",
        "loads",
    ];
    let (core, text): (Vec<_>, Vec<_>) =
        (text.into_iter()).partition(|line| line.contains("runs on"));
    assert_eq!(text, want);
    assert!(
        core.concat()
            .starts_with("  runs on  core.native  requires {"),
        "{core:?}"
    );
    assert_eq!(report["hosts"], provided);

    ws.configure(false, true);
    let (served, added) = ws.added(&ws.guest()).await;
    let added = added.expect("adds");
    let url = served.url("/plugin-every.json");
    let want = [
        "plugin every 0.3.0".to_owned(),
        "  Says it".to_owned(),
        "  runs on  files.here  drivers, functions".to_owned(),
        "plugin files 1.0.0 (files/plugin.json) runs it and sees its options and credentials"
            .to_owned(),
        add::TRUST.to_owned(),
        format!(
            "added to .hephconfig: url {url}, checksum {}",
            added.checksum
        ),
    ];
    assert_eq!(ws.shown(add::render_text(&added)), want);
    assert!(ws.config().contains(&added.checksum));
}

/// Some features of the plugin protocol are optional, and a host that relays its guests' messages may not
/// carry them. `check` of such a host lists the ones it carries. `check` of a guest lists the ones that are
/// off because its host does not carry them, and names the host. The two libraries are the examples
/// `relay_fixture` and `host_fixture` of the crate `plugin-runtime`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_host_does_not_carry_is_told() {
    let ws = Ws::new(&[("passes/note", "a note"), ("guest/note", "a note")]);
    let plugin = |name: &str, example, host: &str, entries: Value| {
        let library =
            hplugin_runtime::built::example("plugin-runtime", example).expect("the library");
        std::fs::copy(&library, ws.root.join(name).join("lib")).expect("copy it");
        let requires = match host {
            "core.native" => {
                let requires = hplugin_runtime::load::required(&library);
                requires.expect("a plugin's library").to_json()
            }
            _ => json!({}),
        };
        let manifest = json!({
            "manifest": 1, "name": name, "version": "1.0.0",
            "host": {"name": host, "requires": requires},
            "entries": entries,
            "assets": {"lib": [{"local": "lib"}]},
        });
        ws.write(&format!("{name}/plugin.json"), &manifest.to_string());
    };
    let hosts = json!({"hosts": "lib"});
    plugin("passes", "relay_fixture", "core.native", hosts);
    let guest = json!({"providers": "lib", "functions": "lib"});
    plugin("guest", "host_fixture", "passes.bare", guest);
    ws.write(
        ".hephconfig",
        "telemetry:\n  enabled: false\nplugins:\n  - path: guest/plugin.json\n  - path: passes/plugin.json\n",
    );
    let ws = Hosted(ws);

    let (_, text, why) = ws.checked("passes").await;
    assert_eq!(why, None);
    let of = |it: &&String| it.starts_with("  host  ") || it.starts_with("    carries  ");
    let said: Vec<_> = text.iter().filter(of).collect();
    let want = [
        "  host  passes.bare",
        "    carries  nothing optional",
        "  host  passes.passes",
        "    carries  artifact.local_path, plugin.assets, run.attached",
    ];
    assert_eq!(said, want);

    let (_, text, why) = ws.checked("guest").await;
    assert_eq!(why, None);
    let off = text
        .iter()
        .find(|line| line.starts_with("  off  run.attached"));
    let off = off.expect("it is off");
    assert!(off.contains("host \"passes.bare\""), "{off}");
}

/// Without a host that takes the guest, every command gives the same reason. `add` writes nothing, `check`
/// checks what it can and then fails, and `list` does not fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guest_without_a_host_is_told_apart() {
    let at = "plugin \"every\" 0.3.0 (manifest <every>)";
    let missing = "entries.drivers needs host \"files.here\", which is not registered. Add the \
                   plugin \"files\" to .hephconfig, before or after this one";
    let on = "plugin \"every\" 0.3.0 (on host \"files.here\" of plugin \"files\" 1.0.0)";
    let (gone, there) = (false, true);
    let requires = |requires| json!({"name": "files.here", "requires": requires});
    let mut advises = requires(json!(1));
    advises["url"] = json!(URL);
    let mut advises_no_url = requires(json!(1));
    advises_no_url["url"] = json!("rm -rf /; https://");
    for (what, host, asks, why) in [
        (
            "no plugin of that name",
            gone,
            requires(json!(1)),
            format!("{at}: {missing}"),
        ),
        (
            "with an address",
            gone,
            advises,
            format!("{at}: {missing}: heph tool plugin add https://h/plugin-files.json"),
        ),
        (
            "with what is no address",
            gone,
            advises_no_url,
            format!("{at}: {missing}"),
        ),
        (
            "no host of that name",
            there,
            json!({"name": "files.there", "requires": 1}),
            format!(
                "{at}: entries.drivers needs host \"files.there\", which plugin \"files\" does not \
                 provide; it provides files.here"
            ),
        ),
        (
            "it asks for more",
            there,
            requires(json!(2)),
            format!(
                "{on}: requires level 2; this host has 1. Use another release of \"every\" or of \
                 plugin \"files\"."
            ),
        ),
        (
            "it asks in another form",
            there,
            requires(json!("one")),
            format!("{on}: no level: \"one\""),
        ),
    ] {
        let ws = Hosted::new();
        let mut manifest = ws.guest();
        manifest["host"] = asks;
        ws.write_guest(&manifest);

        ws.configure(false, host);
        let before = ws.config();
        let (served, added) = ws.added(&manifest).await;
        let refused = format!("{:#}", added.expect_err(what));
        assert_eq!(ws.config(), before, "{what}: nothing is written");
        let url = served.url("/plugin-every.json");
        let refused = refused.replace(&url, "<every>");
        // `add` wrote nothing, so its message does not say "before or after this one". It says to add the
        // host's plugin first.
        let first = match why.split_once(" to .hephconfig, before or after this one") {
            Some((before, add)) => format!("{before} first{add}, then add \"every\" again"),
            None => why.clone(),
        };
        assert_eq!(
            refused,
            format!("checking plugin every 0.3.0: {first}"),
            "{what}"
        );
        let missing_host = match host {
            true => Value::Null,
            false => {
                let url = why.split_once("add https").map(|(_, url)| url);
                let url = url.map(|url| format!("https{url}"));
                json!({"host": "files.here", "plugin": "files", "url": url})
            }
        };

        ws.configure(true, host);
        let (row, text) = ws.listed("every");
        let short = |text: &str| {
            let text = ws.short(text);
            text.replace("every/plugin.json", "<every>")
        };
        assert_eq!(row["error"]["missing_host"], missing_host, "{what}");
        assert_eq!(row["status"], "failed", "{what}");
        assert_eq!(
            short(row["error"]["message"].as_str().expect("why")),
            why,
            "{what}"
        );
        let text: Vec<_> = text.iter().map(|line| short(line)).collect();
        let on = &manifest["host"];
        let name = on["name"].as_str().expect("a host");
        let of = if host {
            " (plugin \"files\" 1.0.0)"
        } else {
            ""
        };
        let want = [
            "every  0.3.0",
            "  Says it",
            "  manifest   <every>",
            &format!("  runs on    {name}{of}  requires {}", on["requires"]),
            &format!("  failed     {why}"),
        ];
        assert_eq!(text, want, "{what}");
        assert_eq!(row["description"], "Says it", "{what}");
        assert_eq!(row["runs_on"][0]["name"], name, "{what}");

        let (report, text, failure) = ws.checked("every").await;
        assert_eq!(short(&failure.expect(what)), why, "{what}");
        assert_eq!(report["status"], "failed", "{what}");
        assert_eq!(report["error"]["missing_host"], missing_host, "{what}");
        assert_eq!(
            short(report["error"]["message"].as_str().expect("why")),
            why,
            "{what}"
        );
        assert_eq!(report["runs_on"], json!([]), "{what}");
        let want = [
            "plugin every 0.3.0 (every/plugin.json)",
            "  Says it",
            "  code  code  local (live)",
            "  asset  note  note  local (live)",
        ];
        assert_eq!(text, want, "{what}");
        let said = format!("{row}{report}{refused}");
        assert!(!said.contains("hunter2"), "{what}: {said}");
    }
}

/// `add` of a plugin that is on this machine writes nothing, and says what to write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_of_a_path_says_what_to_write() {
    let ws = Hosted::new();
    ws.0.write("my plugin/plugin.json", "{}");
    ws.configure(false, true);
    let before = ws.config();
    let engine = ws.0.engine_with(Engine::leave_out_refused_plugins);
    let engine = engine.expect("an engine");
    let root = ws.0.root.display();
    for (given, entry) in [
        (format!("{root}/every/plugin.json"), "every/plugin.json"),
        (format!("{root}/files/../every"), "every/plugin.json"),
        (
            format!("file://{root}/every/plugin.json"),
            "every/plugin.json",
        ),
        (format!("{root}/my plugin"), "\"my plugin/plugin.json\""),
        ("nowhere/plugin.json".to_owned(), "<the manifest's path>"),
    ] {
        let why = add::add(&engine, &ws.0.root, &given).await;
        let why = format!("{:#}", why.expect_err(&given));
        let shown = given.trim_start_matches("file://");
        assert_eq!(
            why,
            format!(
                "{shown:?} is not an http(s) url, and `heph tool plugin add` takes the url of a \
                 published manifest. A manifest on this machine is a `path:` entry; add it to \
                 `plugins:` in .hephconfig yourself:\n  - path: {entry}"
            )
        );
    }
    let why = add::add(&engine, &ws.0.root, "ftp://me:hunter2@h/plugin.json").await;
    let why = format!("{:#}", why.expect_err("no such scheme"));
    assert!(!why.contains("hunter2"), "{why}");
    assert_eq!(ws.config(), before);
}

/// When the lowest host in a chain is refused, `check` blames that one. The plugins between it and the
/// checked plugin have nothing wrong with them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_blames_the_lowest_host() {
    let ws = Hosted::new();
    let below = |name: &str, host: Value| {
        let manifest = json!({
            "manifest": 1, "name": name, "version": "1.0.0", "host": host,
            "entries": {"hosts": "code"}, "assets": {"code": [{"local": "code"}]},
        });
        ws.0.write(&format!("{name}/plugin.json"), &manifest.to_string());
        ws.0.write(&format!("{name}/code"), "");
    };
    let too_new = json!({"name": "core.native", "requires": {"protocol": [98, 99]}});
    below("base", too_new);
    below("middle", json!({"name": "base.h", "requires": 1}));
    let mut manifest = ws.guest();
    manifest["host"]["name"] = json!("middle.h");
    ws.write_guest(&manifest);
    let config = "telemetry:\n  enabled: false\nplugins:\n  - path: every/plugin.json\n  - path: \
                  middle/plugin.json\n  - path: base/plugin.json\n";
    ws.0.write(".hephconfig", config);
    let (_, _, why) = ws.checked("every").await;
    let why = why.expect("it does not load");
    assert!(why.starts_with("plugin \"base\" 1.0.0 "), "{why}");
}

/// A description can have any length and any characters. The commands show it as one line that is safe for a
/// terminal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_description_is_shown_escaped_and_cut() {
    let ws = Hosted::new();
    let mut manifest = ws.guest();
    let long = "x".repeat(300);
    for (is, shown) in [
        (
            "a\nb\t\u{1b}[31mred",
            Some("a\\nb\\t\\x1b[31mred".to_owned()),
        ),
        (&*long, Some(format!("{}…", "x".repeat(197)))),
        (" \n ", None),
    ] {
        manifest["description"] = json!(is);
        ws.write_guest(&manifest);
        ws.configure(false, true);
        let (_served, added) = ws.added(&manifest).await;
        let added = add::render_text(&added.expect("adds"));
        ws.configure(true, true);
        let (row, listed) = ws.listed("every");
        let (report, checked, _) = ws.checked("every").await;
        assert_eq!(
            [&row["description"], &report["description"]],
            [&json!(shown); 2]
        );
        for text in [added, listed, checked] {
            let second = text.get(1).expect("a second line");
            // Without a description, each command goes on with its next line.
            let next = ["  runs on  ", "  manifest  ", "  code  "];
            match &shown {
                Some(shown) => assert_eq!(*second, format!("  {shown}")),
                None => assert!(next.iter().any(|it| second.contains(it)), "{second}"),
            }
        }
    }
}

/// heph skips a key of `host` that it does not know, because it can be advice for a later heph. Only `check`
/// names such keys, so that an author can find a typo in one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_names_skipped_keys() {
    let ws = Hosted::new();
    ws.configure(true, true);
    let mut manifest = ws.guest();
    manifest["host"]["url"] = json!(URL);
    manifest["host"]["prefers"] = json!({"any": ["thing"]});
    manifest["host"]["b\nb"] = json!(null);
    ws.write_guest(&manifest);
    let (report, text, why) = ws.checked("every").await;
    assert_eq!(why, None);
    let skipped = json!([
        {"host": "files.here", "key": "b\nb"},
        {"host": "files.here", "key": "prefers"},
    ]);
    assert_eq!(report["skipped_host_keys"], skipped);
    let skipped: Vec<_> = text
        .iter()
        .filter(|line| line.contains("skipped"))
        .collect();
    let want = [r#""b\nb""#, r#""prefers""#].map(|key| {
        format!("  skipped  {key}  a key of host \"files.here\" that this heph does not know")
    });
    assert_eq!(skipped, want.iter().collect::<Vec<_>>());
}

/// A host whose guests each provide this same host again.
struct Further;

impl Further {
    fn host() -> HostDef {
        HostDef {
            local: "h".to_owned(),
            host: Arc::new(Self),
        }
    }
}

impl PluginHost for Further {
    fn check_requires(&self, _: &str, _: &Value) -> anyhow::Result<()> {
        Ok(())
    }
    fn components(&self) -> &[ComponentKind] {
        &[
            ComponentKind::Hosts,
            ComponentKind::Drivers,
            ComponentKind::Functions,
        ]
    }
    fn requires_summary(&self) -> String {
        "anything".to_owned()
    }
    fn instantiate(&self, _: &PluginInit, _: HostedSource) -> anyhow::Result<PluginParts> {
        Ok(PluginParts {
            hosts: vec![Self::host()],
            ..Default::default()
        })
    }
}

/// Each plugin below the new one sees the options and credentials that it gets, not only the plugin that it
/// names as its host. heph's own plugin sees them too, but gets no line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_names_every_plugin_below() {
    let ws = Hosted::new();
    let below = |name: &str, version: &str, on: &str| {
        let manifest = json!({
            "manifest": 1, "name": name, "version": version,
            "host": {"name": on, "requires": 1},
            "entries": {"hosts": "code"}, "assets": {"code": [{"local": "code"}]},
        });
        ws.0.write(&format!("{name}/plugin.json"), &manifest.to_string());
        ws.0.write(&format!("{name}/code"), "");
    };
    below("top", "2.0.0", "middle.h");
    below("middle", "1.5.0", "own.h");
    let config = "telemetry:\n  enabled: false\nplugins:\n  - path: top/plugin.json\n  - path: \
                  middle/plugin.json\n";
    ws.0.write(".hephconfig", config);
    let engine = ws.0.engine_with(|engine| {
        let own = PluginParts {
            hosts: vec![Further::host()],
            ..Default::default()
        };
        let own = engine.register_plugin("own", |_| Ok(own));
        own.expect("heph's own");
    });
    let mut manifest = ws.guest();
    manifest["host"] = json!({"name": "top.h", "requires": 1});
    manifest["entries"] = json!({"hosts": "code"});
    manifest["assets"] = json!({"code": [{"url": "code", "checksum": sum(b"one")}]});
    let body = Resp::Body(manifest.to_string().into_bytes());
    let served = server::serve(vec![("/plugin-every.json", vec![body])]);
    let url = served.url("/plugin-every.json");
    let added = add::add(&engine.expect("an engine"), &ws.0.root, &url).await;
    let text = add::render_text(&added.expect("adds"));
    let provides = "  provides  hosts, which other plugins can run on".to_owned();
    assert!(text.contains(&provides), "{text:?}");
    let seen: Vec<_> = text
        .iter()
        .filter(|line| line.contains("sees its"))
        .collect();
    let want = [
        "top 2.0.0 (top/plugin.json)",
        "middle 1.5.0 (middle/plugin.json)",
    ]
    .map(|plugin| format!("plugin {plugin} runs it and sees its options and credentials"));
    assert_eq!(seen, want.iter().collect::<Vec<_>>());
}

/// `pack` reads no workspace, so it has no host that can check `requires`.
#[test]
fn pack_says_that_no_host_was_asked() {
    let ws = Hosted::new();
    let options = PackOptions {
        out: ws.0.dir.path().join("dist"),
        dir_encoding: DirEncoding::TarZstd,
        version: None,
        base_url: None,
    };
    let packed = pack::pack(&ws.0.root.join("every/plugin.json"), &options).expect("packs");
    let warning = "warning: plugin \"every\": host \"files.here\" is not known here, so its requires was \
                   not checked";
    assert_eq!(packed.warnings, [warning]);
}

/// A run's report names the plugin that failed, once. It names no plugin when the user cancelled the run, or
/// when the user's own command failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_run_names_the_guest_and_its_host() {
    let ws = Hosted::new();
    ws.configure(true, true);
    let targets = ["fails", "exits", "waits"]
        .map(|name| format!("target(name = \"{name}\", driver = \"every.makes\")\n"));
    ws.0.write("p/BUILD", &targets.concat());
    ws.0.write(
        "q/BUILD",
        "target(name = heph.every.says(\"fails\"), driver = \"every.makes\")\n",
    );
    let engine = ws.0.engine();
    let guest = "plugin \"every\" 0.3.0 (on host \"files.here\" of plugin \"files\" 1.0.0)";
    for (addr, says, named) in [
        ("//p:fails", "nothing to make it of", 1),
        ("//q:it", "nothing to say", 1),
        ("//p:exits", "exit status 3", 0),
    ] {
        let state = engine.new_state();
        let all = ResultOptions::default();
        let at = parse_addr(addr).expect("an address");
        let built = Arc::clone(&engine).result_addr(state.clone(), &at, OutputMatcher::All, &all);
        let why = built.await.err().expect("it fails");
        let failures = state.take_failures_with_logs().await;
        let home = state.heph_home();
        let report =
            ReportContext::gather(&failures, |a| state.was_cancelled(a), home.as_deref(), 0);
        let report = report.with_width(300).render(false);
        drain(state).await;
        // A failure with no target of its own is only in the command's error.
        let said = if report.is_empty() {
            format!("{why:#}")
        } else {
            report
        };
        assert_eq!(said.matches(guest).count(), named, "{addr}: {said}");
        assert_eq!(said.matches(says).count(), 1, "{addr}: {said}");
        if named == 1 {
            // The line ends with the guest's own message, for a function and for a driver: heph adds no
            // advice.
            let line = said.lines().find(|line| line.contains(guest));
            let line = line.expect("a line").trim_end();
            assert!(line.contains(&format!("{guest}: ")), "{addr}: {said}");
            assert!(line.ends_with(says), "{addr}: {said}");
        }
    }

    let state = engine.new_state();
    let all = ResultOptions::default();
    let at = parse_addr("//p:waits").expect("an address");
    let built = Arc::clone(&engine).result_addr(state.clone(), &at, OutputMatcher::All, &all);
    let ran = ws.0.root.join("ran");
    let stop = async {
        while !std::fs::read_to_string(&ran).is_ok_and(|ran| ran.contains("waits")) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        state.ctoken().cancel();
    };
    let (built, ()) = tokio::join!(built, stop);
    let why = built.err().expect("it is stopped");
    assert!(heph::engine::error::is_cancelled(&why), "{why:#}");
    let why = format!("{why:#}");
    assert!(!why.contains("files.here"), "{why}");
    drain(state).await;
}
