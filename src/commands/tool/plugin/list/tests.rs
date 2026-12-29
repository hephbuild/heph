use super::*;
use crate::engine::FeatureOff;
use crate::engine::plugin_listing::describe;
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
        source: "plugin \"go\" 0.42.0 (manifest https://h/rel/go-plugin.json)".to_string(),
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
        source: "plugin \"cloud\" 2.0.0 (manifest https://h/rel/cloud-plugin.json)".to_string(),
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
            "lib": [{"os": "linux", "arch": "amd64", "url": "cloud-lib_linux_amd64.zst",
                     "encoding": "zstd", "checksum": SUM}],
        },
    });
    let src = "https://h/rel/cloud-plugin.json";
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
                {"os": "linux", "arch": "amd64", "url": "go-lib_linux_amd64.zst",
                 "encoding": "zstd", "checksum": SUM},
                {"os": "darwin", "arch": "arm64", "url": "go-lib_darwin_arm64.zst",
                 "encoding": "zstd", "checksum": SUM},
            ],
            "src": [{"url": "go-src.tar.zst", "encoding": "tar+zstd", "checksum": SUM}],
            "protoc": [{"url": "https://u:pw@cdn.example/protoc.tar.zst?token=x",
                        "encoding": "tar+zstd", "checksum": SUM}],
        },
    });
    let src = "https://h/rel/go-plugin.json";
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
            "source": "plugin \"go\" 0.42.0 (manifest https://h/rel/go-plugin.json)",
            "provider": "go",
            "drivers": ["go", "go.test"],
            "functions": ["heph.go.mod"],
            "runners": [],
            "hooks": 1,
            "cache_backends": [],
            "presenters": [],
            "sources": [],
            "version": "0.42.0",
            "hosts": [
                {"name": "buildfile.starlark", "requires": 1, "provides": ["functions"],
                 "protocol": null, "features": null},
                {"name": "core.native", "requires": {"protocol": [1, 1]},
                 "provides": ["drivers", "hooks", "providers"],
                 "protocol": null, "features": null},
            ],
            "skipped_entries": [],
            "manifest": "https://h/rel/go-plugin.json",
            "assets": [
                {"name": "lib", "startup": true, "fetched": true,
                 "url": "https://h/rel/go-lib_linux_amd64.zst", "platform": "linux/amd64"},
                {"name": "protoc", "startup": false, "fetched": false,
                 "url": "https://cdn.example/protoc.tar.zst", "platform": null},
                {"name": "src", "startup": true, "fetched": false,
                 "url": "https://h/rel/go-src.tar.zst", "platform": null},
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
    assert_eq!(doc[0]["hosts"], json!([]), "a builtin runs on no host");
    // No absolute path in what the listing adds (`source` keeps today's
    // meaning, the manifest as the loader names it).
    for row in doc.as_array().expect("rows") {
        let mut added = Vec::new();
        for key in ["manifest", "assets", "hosts", "version"] {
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
            "go  (plugin \"go\" 0.42.0 (manifest https://h/rel/go-plugin.json))",
            "  version    0.42.0",
            "  manifest   https://h/rel/go-plugin.json",
            "  provider   go  (on core.native)",
            "  driver     go  (on core.native)",
            "  driver     go.test  (on core.native)",
            "  function   heph.go.mod  (on buildfile.starlark)",
            "  hooks      1  (on core.native)",
            "  host       buildfile.starlark  requires 1  provides functions",
            "  host       core.native  requires {\"protocol\":[1,1]}  provides drivers, hooks, providers",
            "  asset      lib  start-up, fetched  linux/amd64  https://h/rel/go-lib_linux_amd64.zst",
            "  asset      protoc  lazy, not fetched  https://cdn.example/protoc.tar.zst",
            "  asset      src  start-up, not fetched  https://h/rel/go-src.tar.zst",
            "node  (plugin \"node\" 1.0.0 (manifest /ws/node/plugin.json))",
            "  version    1.0.0",
            "  manifest   node/plugin.json, local (live)",
            "  function   heph.node.app  (on buildfile.starlark)",
            "  host       buildfile.starlark  requires 1  provides functions",
            "  asset      src  start-up, local (live)",
        ]
    );
}

#[test]
fn components_are_listed_by_full_name_under_their_plugin() {
    let (auth, go) = (auth(), go());
    assert_eq!(
        render_text(&[PluginRow::new(&auth, None), PluginRow::new(&go, None)]),
        vec![
            "auth  (builtin plugin \"auth\")",
            "  driver     auth.credential",
            "  function   heph.auth.oidc",
            "  presenter  auth.netrc",
            "  presenter  auth.template",
            "  source     auth.env",
            "go  (plugin \"go\" 0.42.0 (manifest https://h/rel/go-plugin.json))",
            "  provider   go",
            "  driver     go",
            "  driver     go.test",
            "  function   heph.go.mod",
            "  hooks      1",
        ]
    );
}

/// A manifest plugin's cache backends, presenters and sources are listed
/// with the host that runs them, as every other kind is: a backend's line
/// names its schemes, then one line per `https://` host suffix it claims.
#[test]
fn credential_and_cache_kinds_are_listed_on_their_host() {
    let (cloud, info) = (cloud(), cloud_info());
    let row = PluginRow::new(&cloud, Some(&info));
    assert_eq!(
        render_text(std::slice::from_ref(&row)),
        vec![
            "cloud  (plugin \"cloud\" 2.0.0 (manifest https://h/rel/cloud-plugin.json))",
            "  version    2.0.0",
            "  manifest   https://h/rel/cloud-plugin.json",
            "  backend    cloud.store  (objstore://, objs://)  (on core.native)",
            "               https  {bucket}.api.**, api-*.store.example  (under store.example)",
            "               https  **  (under compat.example)",
            "  presenter  cloud.config  (on core.native)",
            "  source     cloud.account  (on core.native)",
            "  host       core.native  requires {\"protocol\":[1,1]}  provides cache_backends, presenters, \
             sources",
            "  asset      lib  start-up, fetched  linux/amd64  \
             https://h/rel/cloud-lib_linux_amd64.zst",
        ]
    );
    let doc = json_of(vec![row]);
    assert_eq!(
        doc[0]["hosts"],
        json!([{"name": "core.native", "requires": {"protocol": [1, 1]},
                "provides": ["cache_backends", "presenters", "sources"],
                "protocol": null, "features": null}])
    );
}

/// A kind this heph does not know is named, escaped, and changes nothing
/// else in the row: its asset is lazy, as nothing loads it.
#[test]
fn skipped_kinds_are_listed() {
    let src = "https://h/rel/go-plugin.json";
    let m = json!({
        "manifest": 1, "name": "go", "version": "0.42.0",
        "host": {"name": "core.native", "requires": {"protocol": [1, 1]}},
        "entries": {"widgets": "ui/w", "drivers": "lib", "a\u{1b}[2J": 3},
        "assets": {
            "lib": [{"url": "go-lib", "checksum": SUM}],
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
        text[5..],
        [
            "  host       core.native  requires {\"protocol\":[1,1]}  provides drivers",
            "  skipped    \"a\\u{1b}[2J\"  a kind of component this heph does not know; upgrade \
             heph to use it",
            "  skipped    \"widgets\"  a kind of component this heph does not know; upgrade heph \
             to use it",
            "  asset      lib  start-up, not fetched  https://h/rel/go-lib",
            "  asset      ui  lazy, not fetched  https://h/rel/go-ui.tar",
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
    assert_eq!(doc[0]["hosts"][1]["features"]["off"], json!([]));
    // The other one is a host that agrees on nothing with a plugin.
    assert_eq!(doc[1]["hosts"][0]["protocol"], Value::Null);
    let host = &doc[1]["hosts"][1];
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
/// else is at top level (no `host` or `provides`). `cache_backends`,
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
        "version",
        "hosts",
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
