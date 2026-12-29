use std::path::PathBuf;

use serde_json::json;

use super::*;

const SRC: &str = "m.json";
const SUM: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

fn parse_with(v: &serde_json::Value, origin: ManifestOrigin) -> Result<Manifest, ManifestError> {
    parse_manifest_bytes(v.to_string().as_bytes(), SRC, origin)
}

fn parse(v: &serde_json::Value) -> Result<Manifest, ManifestError> {
    parse_with(v, ManifestOrigin::Url)
}

fn err(v: &serde_json::Value) -> String {
    parse(v)
        .expect_err("manifest should be refused")
        .to_string()
}

/// What is said of the plugin `x` once its manifest is read.
fn pre(rest: &str) -> String {
    format!("plugin \"x\" (manifest {SRC}): {rest}")
}

fn starlark() -> serde_json::Value {
    json!({"name": "buildfile.starlark", "requires": 1})
}

/// A valid starlark-hosted plugin `x` with one archive asset `src`.
fn base() -> serde_json::Value {
    json!({
        "manifest": 1, "name": "x", "version": "1.0.0",
        "host": starlark(),
        "entries": {"functions": "src/functions.star"},
        "assets": {"src": [{"url": "x.tar.zst", "encoding": "tar+zstd", "checksum": SUM}]}
    })
}

/// A native plugin `x` with a per-platform `lib` (no linux/arm64).
fn native() -> serde_json::Value {
    json!({
        "manifest": 1, "name": "x", "version": "0.42.0",
        "host": {"name": "core.native", "requires": "0.25.0"},
        "entries": {"drivers": "lib", "functions": "lib"},
        "assets": {
            "lib": [
                {"os": "darwin", "arch": "arm64", "encoding": "zstd", "checksum": SUM, "url": "l_darwin.zst"},
                {"os": "linux", "arch": "amd64", "checksum": SUM, "url": "l_linux"}
            ],
            "protoc": [
                {"os": "darwin", "arch": "arm64", "encoding": "zip", "checksum": SUM, "url": "https://h/p.zip"}
            ]
        }
    })
}

fn with(mut v: serde_json::Value, at: &str, value: serde_json::Value) -> serde_json::Value {
    let (parent, key) = at.rsplit_once('/').unwrap();
    v.pointer_mut(parent)
        .and_then(serde_json::Value::as_object_mut)
        .unwrap()
        .insert(key.to_owned(), value);
    v
}

fn without(mut v: serde_json::Value, key: &str) -> serde_json::Value {
    v.as_object_mut().unwrap().remove(key).unwrap();
    v
}

fn url_base() -> ManifestBase {
    ManifestBase::Url("https://h/rel/v1/p.json".to_owned())
}

const PLATFORMS: [(&str, &str); 3] = [("darwin", "arm64"), ("linux", "amd64"), ("linux", "arm64")];

/// The format decides before anything else in the manifest is looked at.
#[test]
fn manifest_version_read_first() {
    for (manifest, want) in [
        (
            json!({"name": "go", "artifacts": []}),
            "no format version: it was published for an older heph; use a release of the plugin \
             made for this one",
        ),
        (
            json!({"manifest": 2, "wat": 1, "name": 3}),
            "format 2; this heph reads up to 1; upgrade heph",
        ),
    ] {
        assert_eq!(err(&manifest), format!("plugin manifest {SRC}: {want}"));
    }
}

/// A wrong type, an unknown field and a missing one are serde's to word; the
/// message says where.
#[test]
fn manifest_strict() {
    let own = json!({"host": starlark(), "path": "src/f.star", "args": 1});
    for (manifest, want) in [
        (
            with(base(), "/manifest", json!("1")),
            "manifest: invalid type",
        ),
        (
            with(base(), "/dependencies", json!({})),
            "dependencies: unknown field",
        ),
        (without(base(), "version"), "missing field `version`"),
        (with(base(), "/host", json!("a.b")), "host: invalid type"),
        (
            with(base(), "/host/config", json!(1)),
            "host.config: unknown field",
        ),
        (
            with(base(), "/host", json!({"name": "a.b"})),
            "host: missing field `requires`",
        ),
        (
            with(base(), "/assets/src/0/path", json!("a")),
            "assets.src[0].path: unknown field",
        ),
        (
            with(base(), "/assets/src/0/checksum", json!(1)),
            "assets.src[0].checksum: invalid type",
        ),
        (
            with(base(), "/entries/functions", own),
            "entries.functions: args: unknown field",
        ),
        (
            with(base(), "/entries/functions", json!(true)),
            "entries.functions: invalid type: boolean `true`, expected a plugin path, or an \
             object with host and path",
        ),
        (
            with(base(), "/entries/functions", json!({"path": "src/f"})),
            "entries.functions: missing field `host`",
        ),
    ] {
        let said = err(&manifest);
        assert!(
            said.contains(&format!("{SRC}: {want}")) || said.contains(&format!("): {want}")),
            "{said}"
        );
    }
}

/// The cap holds while the input streams.
#[test]
fn manifest_size_is_capped() {
    let mut big = base().to_string().into_bytes();
    big.resize(MAX_MANIFEST_BYTES, b' ');
    parse_manifest(&big[..], SRC, ManifestOrigin::Url).unwrap();
    let endless = std::io::Read::chain(&big[..], std::io::repeat(b' '));
    assert_eq!(
        parse_manifest(endless, SRC, ManifestOrigin::Url)
            .unwrap_err()
            .to_string(),
        format!("plugin manifest {SRC}: over 1 MiB; a manifest holds at most 1,048,576 bytes")
    );
}

#[test]
fn checksum_syntax() {
    let at = "/assets/src/0/checksum";
    parse(&with(
        base(),
        at,
        json!(format!("sha256:{}", "a1".repeat(32))),
    ))
    .unwrap();
    for bad in [
        format!("sha256:{}", "A1".repeat(32)),
        format!("sha256:{}", "a".repeat(63)),
        format!("sha256:{}", "a".repeat(66)),
        "a".repeat(64),
        format!("sha512:{}", "a".repeat(128)),
        String::new(),
    ] {
        let said = err(&with(base(), at, json!(bad)));
        let want = format!("assets.src[0].checksum: \"{bad}\" is not sha256: followed by 64");
        assert!(said.contains(&want), "{said}");
    }
}

#[test]
fn asset_selection() {
    let m = parse(&native()).unwrap();
    for (os, arch) in PLATFORMS {
        let p = Platform::new(os, arch);
        let lib = m.assets["lib"].select(&p);
        assert_eq!(lib.is_some(), (os, arch) != ("linux", "arm64"), "{p}");
    }
    // Rust spellings map to Go's for the three supported targets.
    for (rust, go) in [
        (("macos", "aarch64"), ("darwin", "arm64")),
        (("linux", "x86_64"), ("linux", "amd64")),
        (("linux", "aarch64"), ("linux", "arm64")),
    ] {
        assert_eq!(
            Platform::from_rust(rust.0, rust.1),
            Platform::new(go.0, go.1)
        );
    }
    // The order of variants does not matter.
    let mut v = native();
    v["assets"]["lib"].as_array_mut().unwrap().reverse();
    assert_eq!(parse(&v).unwrap(), m);
    // A platform this heph does not know is parsed and never selected; `check`
    // refuses it.
    for (os, arch, want) in [
        ("freebsd", "amd64", "use darwin or linux"),
        ("linux", "aarch64", "use amd64 or arm64"),
    ] {
        let mut v = native();
        v["assets"]["lib"]
            .as_array_mut()
            .unwrap()
            .push(json!({"os": os, "arch": arch, "checksum": SUM, "url": "f"}));
        let m = parse(&v).unwrap();
        assert!(m.assets["lib"].select(&Platform::new(os, arch)).is_none());
        let e = m.check_publishable(None).unwrap_err();
        assert!(e.to_string().ends_with(want), "{e}");
    }
    for (field, bad) in [
        ("os", "Linux"),
        ("os", ""),
        ("arch", "arm 64"),
        ("encoding", "TAR"),
    ] {
        let said = err(&with(
            native(),
            &format!("/assets/lib/0/{field}"),
            json!(bad),
        ));
        let want = format!("assets.lib[0].{field}: \"{bad}\" does not match [a-z0-9_+]+");
        assert!(said.contains(&want), "{said}");
    }
}

/// An encoding of a later heph is refused where it is used, not at parse.
#[test]
fn unknown_encoding_is_refused_on_the_selected_variant() {
    let v = with(native(), "/assets/protoc/0/encoding", json!("tar+xz"));
    let m = parse(&v).unwrap();
    m.select_startup(&Platform::new("darwin", "arm64"), &url_base())
        .unwrap();
    let e = m
        .select_asset("protoc", &Platform::new("darwin", "arm64"), &url_base())
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        pre("asset protoc encoding \"tar+xz\" is not known to this heph; upgrade heph")
    );
    assert!(m.check_publishable(None).is_err());
}

#[test]
fn startup_asset_missing_variant_at_load() {
    // A platform-less start-up asset on another host does not hide `lib`'s gap.
    let mut v = native();
    v["entries"]["functions"] = json!({"host": starlark(), "path": "star/f.star"});
    v["assets"]["star"] = json!([{"url": "s.tar", "encoding": "tar", "checksum": SUM}]);
    let m = parse(&v).unwrap();
    for (os, arch) in PLATFORMS {
        let r = m.select_startup(&Platform::new(os, arch), &url_base());
        if (os, arch) == ("linux", "arm64") {
            assert_eq!(
                r.unwrap_err().to_string(),
                format!("plugin \"x\" 0.42.0 (manifest {SRC}) has no asset lib for linux/arm64")
            );
        } else {
            let names: Vec<&str> = r.unwrap().iter().map(|s| s.name).collect();
            assert_eq!(names, ["lib", "star"]);
        }
    }
    // Lazy: fails at use, with no version or manifest.
    let e = m
        .select_asset("protoc", &Platform::new("linux", "amd64"), &url_base())
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        "plugin \"x\" has no asset protoc for linux/amd64"
    );
}

#[test]
fn asset_rules() {
    let v1 = json!({"os": "linux", "arch": "amd64", "checksum": SUM, "url": "a"});
    let zip =
        json!({"os": "linux", "arch": "arm64", "checksum": SUM, "url": "c", "encoding": "zip"});
    let any = json!({"checksum": SUM, "url": "b", "encoding": "tar"});
    let count = "assets.src: an asset has one variant for every platform, or one per platform";
    let one_source = "assets.src[0]: a variant has exactly one of url and local";
    let local = "assets.src[0]: a local asset is used in place, as it is";
    for (variants, want) in [
        (json!([v1, v1]), count),
        (json!([v1, any]), count),
        (json!([]), count),
        (json!([any, any]), count),
        (
            json!([v1, zip]),
            "assets.src: an asset's variants are all files or all archives",
        ),
        (
            json!([{"url": "a", "local": "b", "checksum": SUM}]),
            one_source,
        ),
        (json!([{"checksum": SUM}]), one_source),
        (
            json!([{"url": "a"}]),
            "assets.src[0]: a url needs a checksum",
        ),
        (json!([{"local": "a", "checksum": SUM}]), local),
        (json!([{"local": "a", "encoding": "tar"}]), local),
        (json!([{"local": "a", "executable": true}]), local),
        (
            json!([{"url": "a", "checksum": SUM, "os": "linux"}]),
            "assets.src[0]: a platform variant states both os and arch",
        ),
        (
            json!([{"url": "a", "checksum": SUM, "encoding": "tar+zstd", "executable": true}]),
            "assets.src[0]: executable is for a file",
        ),
    ] {
        let v = with(base(), "/assets/src", variants);
        let said = parse_with(&v, ManifestOrigin::Path)
            .unwrap_err()
            .to_string();
        assert!(
            said.starts_with(&format!("plugin manifest {SRC}: {want}")),
            "{said}"
        );
    }
}

#[test]
fn asset_name_grammar() {
    let named = |name: &str| {
        let mut v = base();
        v["assets"][name] = json!([{"url": "y", "checksum": SUM}]);
        v
    };
    let (n64, n65) = ("a".repeat(64), "a".repeat(65));
    for ok in ["lib", "protoc", "go-1.23.tar", n64.as_str()] {
        parse(&named(ok)).unwrap_or_else(|e| panic!("{ok}: {e}"));
    }
    for bad in ["Lib", ".x", "-x", "a/b", "", "\u{e9}", n65.as_str()] {
        let said = err(&named(bad));
        assert!(
            said.contains("is not valid; an asset name matches"),
            "{said}"
        );
    }
}

#[test]
fn asset_count_is_capped() {
    let mut v = base();
    for i in 0..1000 {
        v["assets"][format!("a{i}")] = json!([{"url": "y", "checksum": SUM}]);
    }
    assert_eq!(err(&v), pre("1,001 assets; a manifest lists at most 1,000"));
}

fn local(path: &str) -> serde_json::Value {
    with(base(), "/assets/src", json!([{"local": path}]))
}

#[test]
fn local_assets() {
    assert_eq!(
        err(&local(".")),
        pre(
            "a local asset, but the manifest was fetched from a URL; local assets are for path: manifests only"
        )
    );
    let base = ManifestBase::Path(PathBuf::from("/repo/dev/p.json"));
    for (written, want) in [(".", "/repo/dev"), ("./a/b", "/repo/dev/a/b")] {
        let m = parse_with(&local(written), ManifestOrigin::Path).unwrap();
        let s = m.select_startup(&Platform::host(), &base).unwrap();
        assert_eq!(
            s[0].label(),
            format!("asset src ({written} \u{2192} {want})")
        );
    }
    // A local path stays inside the manifest's directory (I19).
    for bad in ["../..", "a/../../b", "/abs", ""] {
        assert!(
            parse_with(&local(bad), ManifestOrigin::Path).is_err(),
            "{bad:?}"
        );
    }
    let mut v = local(".");
    v["assets"]["lib"] = json!([{"url": "y", "checksum": SUM}]);
    assert_eq!(
        parse_with(&v, ManifestOrigin::Path)
            .unwrap_err()
            .to_string(),
        pre("a manifest's assets are all url or all local")
    );
}

#[test]
fn entry_paths() {
    let named = |path: &str| {
        let mut v = with(base(), "/entries/functions", json!(path));
        v["assets"]["lib"] = json!([{"url": "l", "checksum": SUM}]);
        err(&v)
    };
    for (path, want) in [
        (
            "src",
            "entries.functions names src, an archive asset; name a file inside it, src/<relpath>",
        ),
        (
            "lib/x",
            "entries.functions names lib/x, but lib is a file asset; name it lib",
        ),
        (
            "srcs/x",
            "entries.functions names asset \"srcs\", which the manifest does not list",
        ),
    ] {
        assert_eq!(named(path), pre(want));
    }
    for bad in ["../x", "/abs", "a//b", "./a", "", "src/\0", "src/a\\b"] {
        assert!(named(bad).contains("is not a plugin path"), "{bad:?}");
    }
}

#[test]
fn native_entries_one_asset() {
    let mut v = with(native(), "/entries/functions", json!("lib2"));
    v["assets"]["lib2"] = json!([{"url": "l2", "checksum": SUM}]);
    assert_eq!(
        err(&v),
        pre(
            "core.native loads one library; entries.drivers names lib and entries.functions names lib2"
        )
    );
}

/// Every component kind a plugin can return is an `entries` key, the
/// credential and cache-backend kinds included, so a library that serves
/// them can list exactly what it returns.
#[test]
fn entries_every_component_kind() {
    let v = with(
        native(),
        "/entries",
        json!({
            "cache_backends": "lib",
            "sources": "lib",
            "presenters": "lib",
            "runners": "lib",
            "hooks": "lib",
            "functions": "lib",
            "drivers": "lib",
            "providers": "lib"
        }),
    );
    let m = parse(&v).expect("every kind parses");
    let kinds: Vec<EntryKind> = m.entries.iter().map(|e| e.kind).collect();
    assert_eq!(kinds, EntryKind::ALL);
}

#[test]
fn plugin_name_reserved() {
    for name in ["plugin", "core", "heph"] {
        let said = err(&with(base(), "/name", json!(name)));
        let want = format!("plugin manifest {SRC}: plugin name \"{name}\" is reserved");
        assert!(said.starts_with(&want), "{said}");
        assert!(!hplugin::function::STATIC_NAMESPACES.contains(&name) || name == "core");
    }
}

#[test]
fn entry_host_default_and_override() {
    let mut v = native();
    v["entries"] = json!({"drivers": "lib", "providers": "lib", "functions": {"host": starlark(), "path": "star/f.star"}});
    v["assets"]["star"] = json!([{"url": "s.tar", "encoding": "tar", "checksum": SUM}]);
    let m = parse(&v).unwrap();
    let hosts: Vec<(&str, Vec<EntryKind>)> = m
        .hosts()
        .iter()
        .map(|h| {
            (
                h.host.name.as_str(),
                h.entries.iter().map(|e| e.kind).collect(),
            )
        })
        .collect();
    assert_eq!(
        hosts,
        [
            ("buildfile.starlark", vec![EntryKind::Functions]),
            (
                "core.native",
                vec![EntryKind::Providers, EntryKind::Drivers]
            ),
        ]
    );
    assert_eq!(
        m.startup_assets().into_iter().collect::<Vec<_>>(),
        ["lib", "star"]
    );
}

#[test]
fn entry_hosts_refused() {
    let on = |requires: serde_json::Value| json!({"host": {"name": "h.d", "requires": requires}, "path": "src/a"});
    for (manifest, want) in [
        (
            with(base(), "/entries", json!({})),
            "entries is empty; a plugin provides at least one kind",
        ),
        (
            without(base(), "host"),
            "entries.functions is a plain path, but the manifest has no host; add a top-level host, or give the entry its own",
        ),
        (
            with(base(), "/entries", json!({"functions": on(json!(1))})),
            "host buildfile.starlark runs no entry; remove it, or write an entry as a plain path",
        ),
        (
            with(
                base(),
                "/entries/hooks",
                json!({"host": starlark(), "path": "src/h"}),
            ),
            "entries.hooks names host buildfile.starlark, the manifest's default; write it as the plain path \"src/h\"",
        ),
        // Compared as JSON values.
        (
            with(
                base(),
                "/entries",
                json!({"providers": on(json!(1)), "drivers": on(json!(1.0)), "functions": "src/f"}),
            ),
            "entries.providers and entries.drivers both run on h.d with different requires, 1 and 1.0; entries on one host state one requires",
        ),
    ] {
        assert_eq!(err(&manifest), pre(want));
    }
}

/// A kind a later heph adds is skipped, whatever form its value takes, and
/// the entries this heph knows parse as if it were not there.
#[test]
fn unknown_entry_kind_is_skipped() {
    let without = parse(&base()).expect("base parses");
    assert!(without.skipped_entries.is_empty());
    for value in [
        json!("src/w"),
        json!("no-such-asset/w"),
        json!("../not a path"),
        json!({"host": {"name": "wasm.module"}, "path": "src/w", "args": ["--x"]}),
        json!([1, {"a": null}]),
        json!(null),
    ] {
        let mut v = base();
        v["entries"]["widgets"] = value.clone();
        // A near miss of a known key is an unknown one too.
        v["entries"]["Functions"] = value.clone();
        let m = parse(&v).unwrap_or_else(|e| panic!("{value}: {e}"));
        assert_eq!(m.skipped_entries, ["Functions", "widgets"], "{value}");
        assert_eq!(m.entries, without.entries, "{value}");
        assert_eq!(m.startup_assets(), without.startup_assets(), "{value}");
    }
    // It hides no error of the others.
    let mut v = with(base(), "/entries/widgets", json!("src/w"));
    v["entries"]["functions"] = json!("nope/f");
    assert!(parse(&v).is_err());
}

/// With no kind this heph knows, a plugin still parses and provides nothing.
/// Its default host may be the skipped entry's, so it is not "unused".
#[test]
fn only_unknown_entry_kinds_parse_to_no_entries() {
    let m = parse(&with(base(), "/entries", json!({"widgets": "src/w"}))).expect("parses");
    assert_eq!(m.skipped_entries, ["widgets"]);
    assert!(m.host.is_some(), "the fixture has a default host");
    assert!(m.entries.is_empty() && m.hosts().is_empty());
    assert!(m.startup_assets().is_empty());
}
