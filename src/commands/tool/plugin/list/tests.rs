//! What the command prints for each kind of plugin, as text and as JSON.

use super::*;
use crate::engine::FeatureOff;
use crate::engine::plugin_listing::{ProvidedHost, describe};
use crate::engine::plugin_manifest::{
    ManifestBase, ManifestOrigin, Platform, parse_manifest_bytes,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn auth() -> PluginInfo {
    PluginInfo {
        name: "auth".to_string(),
        source: "builtin plugin \"auth\"".to_string(),
        provider: None,
        drivers: vec!["auth.credential".to_string()],
        functions: vec!["heph.auth.oidc".to_string()],
        runners: vec![],
        hooks: 0,
        cache_backends: vec![],
        presenters: vec!["auth.netrc".to_string(), "auth.template".to_string()],
        sources: vec!["auth.env".to_string()],
        hosts: vec![],
        connections: vec![],
    }
}

fn go() -> PluginInfo {
    PluginInfo {
        name: "go".to_string(),
        source: "plugin \"go\" 0.42.0 (manifest https://h/rel/plugin-go.json)".to_string(),
        provider: Some("go".to_string()),
        drivers: vec!["go".to_string(), "go.test".to_string()],
        functions: vec!["heph.go.mod".to_string()],
        runners: vec![],
        hooks: 1,
        cache_backends: vec![],
        presenters: vec![],
        sources: vec![],
        hosts: vec![],
        connections: vec![],
    }
}

/// `cloud`: a cache backend claiming `https://` hosts, a presenter and a
/// source, all from a native `lib`.
fn cloud() -> PluginInfo {
    PluginInfo {
        name: "cloud".to_string(),
        source: "plugin \"cloud\" 2.0.0 (manifest https://h/rel/plugin-cloud.json)".to_string(),
        provider: None,
        drivers: vec![],
        functions: vec![],
        runners: vec![],
        hooks: 0,
        cache_backends: vec![crate::engine::CacheBackendInfo {
            name: "cloud.store".to_string(),
            schemes: vec!["objstore".to_string(), "objs".to_string()],
            https_hosts: vec![
                crate::engine::HttpsHostInfo {
                    suffix: "store.example".to_string(),
                    hosts: vec![
                        "{bucket}.api.**".to_string(),
                        "api-*.store.example".to_string(),
                    ],
                },
                crate::engine::HttpsHostInfo {
                    suffix: "compat.example".to_string(),
                    hosts: vec!["**".to_string()],
                },
            ],
        }],
        presenters: vec!["cloud.config".to_string()],
        sources: vec!["cloud.account".to_string()],
        hosts: vec![],
        connections: vec![],
    }
}

/// `cloud`'s manifest: every credential and cache kind on `core.native`.
fn cloud_manifest() -> (crate::engine::plugin_manifest::Manifest, ManifestBase) {
    let m = json!({
        "manifest": 1, "name": "cloud", "version": "2.0.0",
        "host": {"name": "core.native", "requires": {"protocol": [1, 1]}},
        "entries": {"cache_backends": "lib", "presenters": "lib", "sources": "lib"},
        "assets": {
            "lib": [{"os": "linux", "arch": "amd64", "url": "plugin-cloud-lib_linux_amd64.zst",
                     "encoding": "zstd", "checksum": SUM}],
        },
    });
    let src = "https://h/rel/plugin-cloud.json";
    let parsed = parse_manifest_bytes(m.to_string().as_bytes(), src, ManifestOrigin::Url)
        .expect("cloud manifest parses");
    (parsed, ManifestBase::Url(src.to_owned()))
}

fn cloud_info() -> ManifestPluginInfo {
    let (m, b) = cloud_manifest();
    describe(
        &m,
        &b,
        &Platform::new("linux", "amd64"),
        Path::new(ROOT),
        |_| Some(true),
    )
}

const ROOT: &str = "/ws";
const SUM: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

/// `go`: native drivers, provider and hooks from a per-platform `lib`,
/// Starlark functions from `src`, a lazy `protoc` behind a url carrying
/// userinfo and a token.
fn go_manifest() -> (crate::engine::plugin_manifest::Manifest, ManifestBase) {
    let m = json!({
        "manifest": 1, "name": "go", "version": "0.42.0",
        "host": {"name": "core.native", "requires": {"protocol": [1, 1]}},
        "entries": {
            "providers": "lib", "drivers": "lib", "hooks": "lib",
            "functions": {"host": {"name": "buildfile.starlark", "requires": 1},
                          "path": "src/functions.star"},
        },
        "assets": {
            "lib": [
                {"os": "linux", "arch": "amd64", "url": "plugin-go-lib_linux_amd64.zst",
                 "encoding": "zstd", "checksum": SUM},
                {"os": "darwin", "arch": "arm64", "url": "plugin-go-lib_darwin_arm64.zst",
                 "encoding": "zstd", "checksum": SUM},
            ],
            "src": [{"url": "plugin-go-src.tar.zst", "encoding": "tar+zstd", "checksum": SUM}],
            "protoc": [{"url": "https://u:pw@cdn.example/protoc.tar.zst?token=x",
                        "encoding": "tar+zstd", "checksum": SUM}],
        },
    });
    let src = "https://h/rel/plugin-go.json";
    let parsed = parse_manifest_bytes(m.to_string().as_bytes(), src, ManifestOrigin::Url)
        .expect("go manifest parses");
    (parsed, ManifestBase::Url(src.to_owned()))
}

/// `node`: a `local` Starlark plugin beside the workspace's `.hephconfig`.
fn node_manifest() -> (crate::engine::plugin_manifest::Manifest, ManifestBase) {
    let m = json!({
        "manifest": 1, "name": "node", "version": "1.0.0",
        "host": {"name": "buildfile.starlark", "requires": 1},
        "entries": {"functions": "src/functions.star"},
        "assets": {"src": [{"local": "src"}]},
    });
    let path = PathBuf::from(ROOT).join("node/plugin.json");
    let parsed = parse_manifest_bytes(
        m.to_string().as_bytes(),
        &path.display().to_string(),
        ManifestOrigin::Path,
    )
    .expect("node manifest parses");
    (parsed, ManifestBase::Path(path))
}

fn node() -> PluginInfo {
    PluginInfo {
        name: "node".to_string(),
        source: "plugin \"node\" 1.0.0 (manifest /ws/node/plugin.json)".to_string(),
        provider: None,
        drivers: vec![],
        functions: vec!["heph.node.app".to_string()],
        runners: vec![],
        hooks: 0,
        cache_backends: vec![],
        presenters: vec![],
        sources: vec![],
        hosts: vec![],
        connections: vec![],
    }
}

/// Reads the manifests without loading anything: `lib` is in the store,
/// `protoc` is not.
fn infos() -> (ManifestPluginInfo, ManifestPluginInfo) {
    let platform = Platform::new("linux", "amd64");
    let (gm, gb) = go_manifest();
    let go = describe(&gm, &gb, &platform, Path::new(ROOT), |v| {
        Some(v.encoding.as_str() == "zstd")
    });
    let (nm, nb) = node_manifest();
    let node = describe(&nm, &nb, &platform, Path::new(ROOT), |_| {
        panic!("a local asset is never looked up in the store")
    });
    (go, node)
}

fn json_of(rows: Vec<PluginRow<'_>>) -> Value {
    let mut out = Vec::new();
    output::JsonArgs::<PluginRow<'static>>::try_parse_from(["--json"])
        .expect("--json parses")
        .printer_to(&mut out, output::Style::Compact)
        .list_iter(rows, &output::never_cancelled)
        .expect("print");
    serde_json::from_slice(&out).expect("one JSON document")
}

/// Every JSON string in `v`.
fn strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|v| strings(v, out)),
        Value::Object(o) => o.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}

#[test]
fn plugin_list_json() {
    let (go_info, node_info) = infos();
    let (auth, go, node) = (auth(), go(), node());
    let doc = json_of(vec![
        PluginRow::new(&auth, None),
        PluginRow::new(&go, Some(&go_info)),
        PluginRow::new(&node, Some(&node_info)),
    ]);
    assert_eq!(
        doc[1],
        json!({
            "name": "go",
            "source": "plugin \"go\" 0.42.0 (manifest https://h/rel/plugin-go.json)",
            "provider": "go",
            "drivers": ["go", "go.test"],
            "functions": ["heph.go.mod"],
            "runners": [],
            "hooks": 1,
            "cache_backends": [],
            "presenters": [],
            "sources": [],
            "hosts": [],
            "version": "0.42.0",
            "description": null,
            "runs_on": [
                {"name": "buildfile.starlark", "plugin": "buildfile", "version": null,
                 "requires": 1, "kinds": ["functions"],
                 "protocol": null, "features": null},
                {"name": "core.native", "plugin": null, "version": null,
                 "requires": {"protocol": [1, 1]},
                 "kinds": ["drivers", "hooks", "providers"],
                 "protocol": null, "features": null},
            ],
            "skipped_entries": [],
            "manifest": "https://h/rel/plugin-go.json",
            "assets": [
                {"name": "lib", "startup": true, "fetched": true,
                 "url": "https://h/rel/plugin-go-lib_linux_amd64.zst", "platform": "linux/amd64"},
                {"name": "protoc", "startup": false, "fetched": false,
                 "url": "https://cdn.example/protoc.tar.zst", "platform": null},
                {"name": "src", "startup": true, "fetched": false,
                 "url": "https://h/rel/plugin-go-src.tar.zst", "platform": null},
            ],
            "local": false,
            "status": "ok",
            "refused": null,
            "error": null,
        })
    );
    assert_eq!(doc[2]["local"], json!(true));
    assert_eq!(doc[2]["manifest"], json!("node/plugin.json"));
    assert_eq!(
        doc[2]["assets"],
        json!([{"name": "src", "startup": true, "fetched": null, "url": null, "platform": null}])
    );
    assert_eq!(doc[0]["runs_on"], json!([]), "a builtin runs on no host");
    // No absolute path in what the listing adds (`source` keeps today's
    // meaning, the manifest as the loader names it).
    for row in doc.as_array().expect("rows") {
        let mut added = Vec::new();
        for key in ["manifest", "assets", "runs_on", "version"] {
            strings(&row[key], &mut added);
        }
        for s in added {
            assert!(!s.starts_with('/'), "{s} is an absolute path");
        }
    }
    let text = render_text(&[
        PluginRow::new(&go, Some(&go_info)),
        PluginRow::new(&node, Some(&node_info)),
    ]);
    assert_eq!(
        text,
        vec![
            "go  0.42.0",
            "  manifest   https://h/rel/plugin-go.json",
            "  code       lib  plugin-go-lib_linux_amd64.zst  linux/amd64 (this machine)  downloaded",
            "  code       src  plugin-go-src.tar.zst  not downloaded yet",
            "  runs on    buildfile.starlark  requires 1",
            "  runs on    core.native  requires {\"protocol\":[1,1]}",
            "  provider   go  (on core.native)",
            "  driver     go  (on core.native)",
            "  driver     go.test  (on core.native)",
            "  function   heph.go.mod  (on buildfile.starlark)",
            "  hooks      1  (on core.native)",
            "  asset      protoc  https://cdn.example/protoc.tar.zst  not downloaded yet",
            "node  1.0.0",
            "  manifest   node/plugin.json, local (live)",
            "  code       src  local (live)",
            "  runs on    buildfile.starlark  requires 1",
            "  function   heph.node.app",
        ]
    );
}

#[test]
fn components_are_listed_by_full_name_under_their_plugin() {
    let go = PluginInfo {
        source: "builtin plugin \"go\"".to_string(),
        ..go()
    };
    let auth = auth();
    assert_eq!(
        render_text(&[PluginRow::new(&auth, None), PluginRow::new(&go, None)]),
        vec![
            "auth  (builtin)",
            "  driver     auth.credential",
            "  function   heph.auth.oidc",
            "  presenter  auth.netrc",
            "  presenter  auth.template",
            "  source     auth.env",
            "go  (builtin)",
            "  provider   go",
            "  driver     go",
            "  driver     go.test",
            "  function   heph.go.mod",
            "  hooks      1",
        ]
    );
}

/// `node` with `version` and `assets`, whose manifest is at `base`, on
/// linux/amd64 with nothing downloaded, as text.
fn node_text(base: ManifestBase, version: &str, assets: Value) -> Vec<String> {
    let mut all =
        json!({"src": [{"url": "plugin-node-src.tar", "encoding": "tar", "checksum": SUM}]});
    let more = assets.as_object().expect("assets").clone();
    all.as_object_mut().expect("assets").extend(more);
    let m = json!({
        "manifest": 1, "name": "node", "version": version,
        "host": {"name": "buildfile.starlark", "requires": 1},
        "entries": {"functions": "src/functions.star"},
        "assets": all,
    });
    let origin = match &base {
        ManifestBase::Url(_) => ManifestOrigin::Url,
        ManifestBase::Path(_) => ManifestOrigin::Path,
    };
    let m = parse_manifest_bytes(m.to_string().as_bytes(), "src", origin).expect("parses");
    let platform = Platform::new("linux", "amd64");
    let info = describe(&m, &base, &platform, Path::new(ROOT), |_| Some(false));
    render_text(&[PluginRow::new(&node(), Some(&info))])
}

/// A file beside the manifest is shown by its name, any other by its whole
/// address: for a url and for a path, in the workspace, at its root and
/// outside it. The one asset that is the plugin is its `code`, unnamed.
#[test]
fn an_asset_beside_its_manifest_is_shown_by_file_name() {
    let url = |url: &str| json!([{"url": url, "checksum": SUM}]);
    let assets = json!({
        "deep": url("sub/tool"),
        "far": url("https://cdn.example/rel/tool"),
        "near": [{"os": "linux", "arch": "amd64", "url": "tool", "checksum": SUM}],
    });
    let far = "  asset      far  https://cdn.example/rel/tool  not downloaded yet";
    let near = "  asset      near  tool  linux/amd64 (this machine)  not downloaded yet";
    let path = |p: &str| ManifestBase::Path(PathBuf::from(p));
    for (base, deep) in [
        (
            ManifestBase::Url("https://u:pw@h/rel/node.json?token=a/b".to_owned()),
            "https://h/rel/sub/tool",
        ),
        (path("/ws/rel/node.json"), "rel/sub/tool"),
        (path("/ws/node.json"), "sub/tool"),
        (path("/opt/rel/node.json"), "/opt/rel/sub/tool"),
    ] {
        let text = node_text(base, "1.0.0", assets.clone());
        let deep = format!("  asset      deep  {deep}  not downloaded yet");
        assert_eq!(
            text[2],
            "  code       plugin-node-src.tar  not downloaded yet"
        );
        assert_eq!(text[5..], [&deep, far, near], "{text:#?}");
    }
}

/// A `local` asset is shown with where it is, and as live: the plugin's own
/// files as its `code`, any other by name.
#[test]
fn a_local_asset_is_shown_where_it_is() {
    let base = |p: &str| ManifestBase::Path(PathBuf::from(p));
    let assets = json!({"src": [{"local": "src"}], "data": [{"local": "a/data.txt"}]});
    let text = node_text(base("/ws/node/plugin.json"), "dev", assets);
    assert_eq!(text[2], "  code       src  local (live)");
    assert_eq!(text[5], "  asset      data  node/a/data.txt  local (live)");
    // The workspace itself is the plugin.
    let assets = json!({"src": [{"local": "."}]});
    let text = node_text(base("/ws/plugin.json"), "dev", assets);
    assert_eq!(text[2], "  code       local (live)");
}

/// An asset for other machines alone says so, and not that it can be
/// downloaded.
#[test]
fn an_asset_without_a_file_for_this_machine_says_so() {
    let assets = json!({"tool": [
        {"os": "darwin", "arch": "arm64", "url": "tool-mac", "checksum": SUM},
    ]});
    let base = ManifestBase::Url("https://h/rel/node.json".to_owned());
    let text = node_text(base, "1.0.0", assets);
    assert_eq!(
        text.last().map(String::as_str),
        Some("  asset      tool  no file for linux/amd64 (this machine)")
    );
}

/// The version is the publisher's: it neither reaches the terminal as a
/// control sequence nor adds a line.
#[test]
fn a_version_is_shown_escaped() {
    let base = ManifestBase::Url("https://h/rel/node.json".to_owned());
    let text = node_text(base, "1\u{1b}[2J\n  status", json!({}));
    assert_eq!(text[0], "node  1\\u{1b}[2J\\n  status");
}

/// A refused plugin has its name, its version if the manifest has one, and where
/// that is, each once. The name is the publisher's, and shown escaped.
#[test]
fn a_refused_plugin_is_named_once() {
    let src = "https://h/rel/plugin-go.json";
    for (manifest, first) in [
        (
            r#"{"name": "go", "version": "0.9.0", "artifacts": []}"#,
            "go  0.9.0",
        ),
        (r#"{"name": "go", "artifacts": []}"#, "go"),
        (
            r#"{"name": "G\u001b[31m", "artifacts": []}"#,
            "G\\u{1b}[31m",
        ),
    ] {
        let error = parse_manifest_bytes(manifest.as_bytes(), src, ManifestOrigin::Url)
            .expect_err("from before the protocol");
        let plugin = RefusedPlugin::of_manifest(&error, &ManifestBase::Url(src.to_owned()))
            .expect("refused");
        assert_eq!(
            render_text(&[PluginRow::refused(&plugin, src.to_owned(), &[])]),
            [
                first,
                &format!("  manifest   {src}"),
                &format!("  refused    {}", plugin.message()),
            ]
        );
    }
}

/// A plugin that failed is named as far as it is known: one whose manifest was
/// not read by where that is, once.
#[test]
fn a_failed_plugin_is_named_once() {
    let failed = |name, version: Option<&str>, manifest: Option<&str>| {
        let error = ErrorRow::new(&anyhow::anyhow!("why"), "why".to_owned());
        render_text(&[PluginRow {
            version: version.map(str::to_owned),
            manifest: manifest.map(str::to_owned),
            error: Some(error),
            ..PluginRow::empty(name, "")
        }])
    };
    let (path, why) = ("missing/plugin.json", "  failed     why");
    let manifest = "  manifest   missing/plugin.json";
    assert_eq!(
        failed("go", Some("1.0.0"), Some(path)),
        ["go  1.0.0", manifest, why]
    );
    assert_eq!(
        failed(path, None, Some(path)),
        ["missing/plugin.json  (manifest not read)", why]
    );
    assert_eq!(failed("nope", None, None), ["nope  (builtin)", why]);
}

/// A host that a plugin provides is a component of it, by full name. The host
/// that it runs on is not: a plugin can have both.
#[test]
fn a_provided_host_is_told_from_the_one_it_runs_on() {
    let info = cloud_info();
    let host = |name: &str| ProvidedHost {
        name: name.to_owned(),
        kinds: vec!["functions"],
        requires: "level 1".to_owned(),
        carries: None,
    };
    let builtin = PluginInfo {
        hosts: vec![host("auth.js"), host("auth.lua")],
        ..auth()
    };
    let manifest = PluginInfo {
        hosts: vec![host("cloud.js")],
        ..cloud()
    };
    let rows = vec![
        PluginRow::new(&builtin, None),
        PluginRow::new(&manifest, Some(&info)),
    ];
    let hosts = |row: &PluginRow<'_>| {
        let mut text = render_text(std::slice::from_ref(row));
        text.retain(|l| l.starts_with("  host ") || l.starts_with("  runs on "));
        text
    };
    assert_eq!(
        hosts(&rows[0]),
        ["  host       auth.js", "  host       auth.lua"]
    );
    assert_eq!(
        hosts(&rows[1]),
        [
            "  runs on    core.native  requires {\"protocol\":[1,1]}",
            "  host       cloud.js",
        ]
    );
    let doc = json_of(rows);
    assert_eq!(
        doc[0]["hosts"],
        json!([{"name": "auth.js"}, {"name": "auth.lua"}])
    );
    assert_eq!(doc[0]["runs_on"], json!([]));
    assert_eq!(doc[1]["hosts"], json!([{"name": "cloud.js"}]));
    assert_eq!(doc[1]["runs_on"][0]["name"], "core.native");
}

/// A manifest plugin's cache backends, presenters and sources are listed as
/// every other kind is: a backend's line names its schemes, then one line per
/// `https://` host suffix it claims. All are on one host, so none names it.
#[test]
fn credential_and_cache_kinds_are_listed_on_their_host() {
    let (cloud, info) = (cloud(), cloud_info());
    let row = PluginRow::new(&cloud, Some(&info));
    assert_eq!(
        render_text(std::slice::from_ref(&row)),
        vec![
            "cloud  2.0.0",
            "  manifest   https://h/rel/plugin-cloud.json",
            "  code       plugin-cloud-lib_linux_amd64.zst  linux/amd64 (this machine)  downloaded",
            "  runs on    core.native  requires {\"protocol\":[1,1]}",
            "  backend    cloud.store  (objstore://, objs://)",
            "               https  {bucket}.api.**, api-*.store.example  (under store.example)",
            "               https  **  (under compat.example)",
            "  presenter  cloud.config",
            "  source     cloud.account",
        ]
    );
    let doc = json_of(vec![row]);
    assert_eq!(
        doc[0]["runs_on"],
        json!([{"name": "core.native", "plugin": null, "version": null,
                "requires": {"protocol": [1, 1]},
                "kinds": ["cache_backends", "presenters", "sources"],
                "protocol": null, "features": null}])
    );
}

/// A kind this heph does not know is named, escaped, and changes nothing
/// else in the row: its asset is lazy, as nothing loads it.
#[test]
fn skipped_kinds_are_listed() {
    let src = "https://h/rel/plugin-go.json";
    let m = json!({
        "manifest": 1, "name": "go", "version": "0.42.0",
        "host": {"name": "core.native", "requires": {"protocol": [1, 1]}},
        "entries": {"widgets": "ui/w", "drivers": "lib", "a\u{1b}[2J": 3},
        "assets": {
            "lib": [{"url": "plugin-go-lib", "checksum": SUM}],
            "ui": [{"url": "go-ui.tar", "encoding": "tar", "checksum": SUM}],
        },
    });
    let m = parse_manifest_bytes(m.to_string().as_bytes(), src, ManifestOrigin::Url)
        .expect("an unknown kind is skipped");
    let info = describe(
        &m,
        &ManifestBase::Url(src.to_owned()),
        &Platform::new("linux", "amd64"),
        Path::new(ROOT),
        |_| Some(false),
    );
    let plugin = PluginInfo {
        provider: None,
        functions: vec![],
        hooks: 0,
        ..go()
    };
    let row = PluginRow::new(&plugin, Some(&info));
    let text = render_text(std::slice::from_ref(&row));
    assert_eq!(
        text[6..],
        [
            "  skipped    \"a\\u{1b}[2J\"  a kind of component this heph does not know; upgrade \
             heph to use it",
            "  skipped    \"widgets\"  a kind of component this heph does not know; upgrade heph \
             to use it",
            "  asset      ui  go-ui.tar  not downloaded yet",
        ]
    );
    assert_eq!(
        json_of(vec![row])[0]["skipped_entries"],
        json!(["a\u{1b}[2J", "widgets"])
    );
}

/// A plugin without a feature is `partial`, and its lines say which, why, what
/// comes of it and who has to upgrade. One with all of them has the number
/// alone.
#[test]
fn partial_row() {
    use hplugin_abi::agree::{OffReason, Side, Spoken};

    let (info, _) = infos();
    let off = |name: &str, reason, effect| FeatureOff {
        name: name.to_owned(),
        side: Side::Plugin,
        reason,
        effect,
    };
    let with = |off: Vec<FeatureOff>, picked| {
        let connection = PluginConnection {
            spoken: Spoken {
                picked,
                heph: (1, 13),
                plugin: (1, 9),
            },
            on: vec!["driver".to_owned()],
            off,
            not_implemented: vec![],
            host: None,
        };
        PluginInfo {
            connections: vec![("core.native".to_owned(), connection)],
            ..go()
        }
    };
    let limited = with(
        vec![
            off(
                "driver.preflight",
                OffReason::Predates(Side::Plugin),
                Some("inputs are fetched first"),
            ),
            off("later", OffReason::Predates(Side::Heph), None),
        ],
        9,
    );
    let good = with(vec![], 13);
    let (good, limited) = (
        PluginRow::new(&good, Some(&info)),
        PluginRow::new(&limited, Some(&info)),
    );
    let lines = |row: &PluginRow<'_>| {
        let text = render_text(std::slice::from_ref(row));
        let of = |l: &String| l.starts_with("  status ") || l.starts_with("  off ");
        text.into_iter().filter(of).collect::<Vec<_>>()
    };
    assert_eq!(lines(&good), ["  status     ok, protocol 13"]);
    let version = &info.version;
    assert_eq!(
        lines(&limited),
        [
            "  status     partial, protocol 9 (heph: 13)".to_owned(),
            format!(
                "  off        driver.preflight  go {version} predates it: inputs are fetched \
                 first; install a newer release of the plugin"
            ),
            "  off        later             this heph predates it; upgrade heph".to_owned(),
        ]
    );
    let doc = json_of(vec![good, limited]);
    assert_eq!(
        (&doc[0]["status"], &doc[1]["status"]),
        (&json!("ok"), &json!("partial"))
    );
    assert_eq!(doc[0]["runs_on"][1]["features"]["off"], json!([]));
    // The other one is a host that agrees on nothing with a plugin.
    assert_eq!(doc[1]["runs_on"][0]["protocol"], Value::Null);
    let host = &doc[1]["runs_on"][1];
    assert_eq!(
        host["protocol"],
        json!({"picked": 9, "plugin": [1, 9], "heph": [1, 13]})
    );
    assert_eq!(
        host["features"],
        json!({
            "on": ["driver"],
            "off": [
                {"name": "driver.preflight", "side": "plugin", "reason": "predates",
                 "upgrade": "plugin", "differs_at": null, "effect": "inputs are fetched first"},
                {"name": "later", "side": "plugin", "reason": "predates",
                 "upgrade": "heph", "differs_at": null, "effect": null},
            ],
            "not_implemented": [],
        })
    );
}

/// Today's keys keep their values, the new ones are added, and nothing
/// else is at top level (no `host` or `kinds`). `cache_backends`,
/// `presenters` and `sources` (master's, since contract 2) are among
/// today's keys, from `PluginInfo`'s own serialization.
#[test]
fn list_json_keeps_keys() {
    let (go_info, _) = infos();
    let (auth, cloud, go) = (auth(), cloud(), go());
    let doc = json_of(vec![
        PluginRow::new(&auth, None),
        PluginRow::new(&cloud, None),
        PluginRow::new(&go, Some(&go_info)),
    ]);
    let before = serde_json::to_value([&auth, &cloud, &go]).expect("PluginInfo serializes");
    assert_eq!(
        doc[1]["cache_backends"],
        json!([{
            "name": "cloud.store",
            "schemes": ["objstore", "objs"],
            "https_hosts": [
                {"suffix": "store.example", "hosts": ["{bucket}.api.**", "api-*.store.example"]},
                {"suffix": "compat.example", "hosts": ["**"]},
            ],
        }])
    );
    // Asserted on their own, not only through `before`: a field
    // `PluginInfo` stopped serializing would vanish from both sides.
    assert_eq!(
        (&doc[0]["presenters"], &doc[0]["sources"]),
        (
            &json!(["auth.netrc", "auth.template"]),
            &json!(["auth.env"])
        ),
        "each credential presenter and source, by full name"
    );
    assert_eq!(
        (&doc[2]["presenters"], &doc[2]["sources"]),
        (&json!([]), &json!([])),
        "a plugin with none has empty lists"
    );
    let added = [
        "description",
        "version",
        "runs_on",
        "skipped_entries",
        "manifest",
        "assets",
        "local",
        "status",
        "refused",
        "error",
    ];
    for (row, old) in doc
        .as_array()
        .expect("rows")
        .iter()
        .zip(before.as_array().expect("old"))
    {
        let row = row.as_object().expect("row");
        let old = old.as_object().expect("old row");
        for (k, v) in old {
            assert_eq!(row.get(k), Some(v), "{k} keeps its value");
        }
        let mut keys: Vec<&str> = row.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut want: Vec<&str> = old.keys().map(String::as_str).chain(added).collect();
        want.sort_unstable();
        assert_eq!(keys, want);
    }
}

#[test]
fn record_keys_subset_of_fields() -> anyhow::Result<()> {
    let (go_info, _) = infos();
    output::check_keys(&PluginRow::new(&go(), Some(&go_info)))?;
    output::check_keys(&PluginRow::new(&cloud(), Some(&cloud_info())))
}
