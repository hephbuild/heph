//! What a manifest may say and how it is read, and what is refused.

use std::path::{Component, Path, PathBuf};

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
        "host": {"name": "core.native", "requires": {"protocol": [1, 1]}},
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
            json!({"name": "go", "assets": {}}),
            "no format version; a manifest states \"manifest\": 1",
        ),
        (
            json!({"manifest": 2, "wat": 1, "name": 3}),
            "format 2; this heph reads up to 1; upgrade heph",
        ),
    ] {
        assert_eq!(err(&manifest), format!("plugin manifest {SRC}: {want}"));
    }
}

/// A released manifest from before the format version, byte for byte. It stays
/// pinned in workspaces for good, so every later heph has to read its name and
/// its version.
#[test]
fn a_released_manifest_from_before_the_protocol_is_named() {
    let released = include_bytes!("testdata/released_before_protocol.json");
    let name = serde_json::from_slice::<serde_json::Value>(released).expect("json")["name"].clone();
    for (origin, help) in [
        (
            ManifestOrigin::Url,
            "Use the URL of a release made for this heph.",
        ),
        (ManifestOrigin::Path, "Rebuild or repack it."),
        (ManifestOrigin::Pack, "Rebuild or repack it."),
    ] {
        let e = parse_manifest_bytes(released, SRC, origin).unwrap_err();
        assert!(e.built_before().is_some());
        assert_eq!(
            e.to_string(),
            format!(
                "plugin {name} v1.0.0-alpha-build.675.4635+g0a5ff686 (manifest {SRC}) was \
                 built before heph's plugin protocol. {help}"
            )
        );
    }
}

/// A manifest with `artifacts` and no format version needs only a name to be
/// recognized, whatever its other fields hold.
#[test]
fn a_manifest_from_before_the_protocol_is_read_for_its_name_alone() {
    let said = |manifest: &str| {
        let e = parse_manifest_bytes(manifest.as_bytes(), SRC, ManifestOrigin::Url).unwrap_err();
        (e.built_before().is_some(), e.to_string())
    };
    let before = |name| {
        let text = format!(
            "plugin \"{name}\" (manifest {SRC}) was built before heph's plugin protocol. Use the \
             URL of a release made for this heph."
        );
        (true, text)
    };
    for manifest in [
        r#"{"name": "go", "artifacts": []}"#,
        r#"{"name": "go", "artifacts": 1, "version": 2, "wat": null, "entries": []}"#,
    ] {
        assert_eq!(said(manifest), before("go"));
    }
    // No plugin can have this name. The message still shows it, escaped.
    let (is_before, text) = said(r#"{"name": "G\u001b[31m", "artifacts": []}"#);
    assert!(is_before && !text.contains('\u{1b}'), "{text}");
    for manifest in [
        r#"{"artifacts": []}"#,
        r#"{"name": 1, "artifacts": []}"#,
        r#"{"name": "go", "version": "1"}"#,
        r#"{"manifest": 1, "name": "go", "artifacts": []}"#,
    ] {
        assert!(!said(manifest).0, "{manifest}");
    }
}

/// Any string as the `requires` of `core.native` marks a plugin from before the
/// protocol, on the default host or on an entry's own.
#[test]
fn a_string_requires_is_from_before_the_protocol() {
    for requires in ["0.28.0", "99.0.0", "wat"] {
        let host = json!({"name": "core.native", "requires": requires});
        let own = with(
            without(native(), "host"),
            "/entries",
            json!({"drivers": {"host": host, "path": "lib"}}),
        );
        for v in [with(native(), "/host", host.clone()), own] {
            let e = parse(&v).unwrap_err();
            assert!(e.built_before().is_some());
            assert_eq!(
                e.to_string(),
                format!(
                    "plugin \"x\" 0.42.0 (manifest {SRC}) was built before heph's plugin \
                     protocol. Use the URL of a release made for this heph."
                )
            );
        }
    }
    // Only older manifests for `core.native` have a version there. A string is a
    // valid `requires` for any other host.
    let other = json!({"name": "wasm.module", "requires": "1.0"});
    parse(&with(base(), "/host", other)).expect("another host's own format");
}

/// A key this heph does not know changes nothing, at any level, and is named
/// by where it is.
#[test]
fn unknown_keys_are_ignored() {
    let own = json!({"host": {"name": "a.b", "requires": 1}, "path": "src/f.star"});
    let plain = with(base(), "/entries/drivers", own);
    let mut parsed = parse(&plain).unwrap();
    assert!(parsed.skipped_keys.is_empty());
    for (at, key) in [
        ("/dependencies", "dependencies"),
        ("/host/config", "host.config"),
        ("/assets/src/0/path", "assets.src[0].path"),
        ("/entries/drivers/args", "entries.drivers.args"),
        (
            "/entries/drivers/host/config",
            "entries.drivers.host.config",
        ),
    ] {
        parsed.skipped_keys = vec![key.to_owned()];
        for value in [json!(null), json!("a"), json!({"b": [1]})] {
            let read = parse(&with(plain.clone(), at, value.clone()));
            assert_eq!(read.as_ref(), Ok(&parsed), "{at}: {value}");
        }
    }
    // So a misspelled optional key counts as left out.
    let mut misspelled = without(plain, "host");
    misspelled["hosts"] = starlark();
    assert_eq!(
        err(&misspelled),
        pre(
            "entries.functions is a plain path, but the manifest has no host; add a top-level \
             host, or give the entry its own"
        )
    );
}

/// serde words the error for a wrong type or a missing field. The message adds
/// where it is.
#[test]
fn known_keys_are_checked() {
    for (manifest, want) in [
        (
            with(base(), "/manifest", json!("1")),
            "manifest: invalid type",
        ),
        (without(base(), "version"), "missing field `version`"),
        (with(base(), "/host", json!("a.b")), "host: invalid type"),
        (
            with(base(), "/host/url", json!(1)),
            "host.url: invalid type",
        ),
        (
            with(base(), "/description", json!(1)),
            "description: invalid type",
        ),
        (
            with(base(), "/host", json!({"name": "a.b"})),
            "host a.b has no requires",
        ),
        (
            with(
                base(),
                "/entries/functions",
                json!({"host": {"name": "h.d", "requires": null}, "path": "src/f"}),
            ),
            "entries.functions: host h.d has no requires",
        ),
        (
            with(base(), "/assets/src/0/checksum", json!(1)),
            "assets.src[0].checksum: invalid type",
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
    // A lazy asset fails at use, with no version or manifest in the message.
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
    for (written, want) in [
        (".", "/repo/dev"),
        ("a", "/repo/dev/a"),
        ("./a/./b/", "/repo/dev/a/b"),
        ("..a/b..", "/repo/dev/..a/b.."),
        ("%2e%2e/a", "/repo/dev/%2e%2e/a"),
    ] {
        let m = parse_with(&local(written), ManifestOrigin::Path).unwrap();
        let s = m.select_startup(&Platform::host(), &base).unwrap();
        assert_eq!(s[0].label(), format!("asset src ({want})"));
    }
    // A local path stays inside the manifest's directory: parsing refuses any
    // other, and resolving one that was not parsed does not leave it either.
    for bad in ["", "..", "../b", "a/..", "a/../../b", "./../b", "/", "/abs"] {
        assert_eq!(
            parse_with(&local(bad), ManifestOrigin::Path)
                .unwrap_err()
                .to_string(),
            pre(&format!(
                "asset src local \"{bad}\" is not a path inside the manifest's directory"
            ))
        );
        let resolved = url::resolve_local(bad, Path::new("/repo/dev/p.json"));
        assert!(
            resolved.starts_with("/repo/dev")
                && !resolved.components().any(|c| c == Component::ParentDir),
            "{bad:?}: {resolved:?}"
        );
    }
    // Beside a local asset, a url is absolute.
    let mut v = local(".");
    v["assets"]["lib"] = json!([{"url": "y", "checksum": SUM}]);
    assert_eq!(
        parse_with(&v, ManifestOrigin::Path)
            .unwrap_err()
            .to_string(),
        pre(
            "asset lib has a relative url, but the manifest has local assets; name a file beside the manifest with local, or write an absolute url"
        )
    );
    v["assets"]["lib"] = json!([{"url": "https://h/y", "checksum": SUM}]);
    let m = parse_with(&v, ManifestOrigin::Path).unwrap();
    let lib = m.select_asset("lib", &Platform::host(), &base).unwrap();
    assert_eq!(lib.label(), "asset lib (https://h/y)");
}

/// The url or path the asset at `url` is fetched from.
fn resolve(url: &str, base: &ManifestBase) -> Result<String, String> {
    resolve_url(url, base).map(|source| match source {
        ResolvedSource::Url(url) => url.into(),
        ResolvedSource::File { path } | ResolvedSource::Local { path } => {
            path.display().to_string()
        }
    })
}

#[test]
fn relative_url_in_a_url_manifest() {
    let pinned = "https://h/rel/v1/p.json";
    for (base, url, want) in [
        (pinned, "a.tar", "https://h/rel/v1/a.tar"),
        (pinned, "./a.tar", "https://h/rel/v1/a.tar"),
        (pinned, "x/y/a.tar", "https://h/rel/v1/x/y/a.tar"),
        (pinned, "x/../a.tar", "https://h/rel/v1/a.tar"),
        (pinned, "../v0/a.tar", "https://h/rel/v0/a.tar"),
        (pinned, "%2e%2e/a.tar", "https://h/rel/a.tar"),
        // The root is as far up as `..` goes.
        (pinned, "../../../a.tar", "https://h/a.tar"),
        (pinned, "/a.tar", "https://h/a.tar"),
        (pinned, "//cdn/a.tar", "https://cdn/a.tar"),
        (pinned, "a%20b.tar", "https://h/rel/v1/a%20b.tar"),
        (pinned, "a b.tar", "https://h/rel/v1/a%20b.tar"),
        (pinned, "./@s/a:b.tar", "https://h/rel/v1/@s/a:b.tar"),
        (pinned, "a.tar?sig=x", "https://h/rel/v1/a.tar?sig=x"),
        // The asset's url does not get the query and fragment of the base.
        ("https://h/d/p.json?t=/x/y", "a.tar", "https://h/d/a.tar"),
        ("https://h/d/p.json#x/y", "a.tar", "https://h/d/a.tar"),
        // The credentials of the base go only to its own host.
        ("https://u:pw@h/p.json", "a.tar", "https://u:pw@h/a.tar"),
        ("https://u:pw@h/p.json", "//cdn/a.tar", "https://cdn/a.tar"),
        ("https://[::1]:8080/p.json", "a", "https://[::1]:8080/a"),
        ("https://h", "a.tar", "https://h/a.tar"),
        ("https://h/x/../d/p.json", "../a.tar", "https://h/a.tar"),
    ] {
        let base = ManifestBase::Url(base.to_owned());
        assert_eq!(
            resolve(url, &base).as_deref(),
            Ok(want),
            "{url} at {base:?}"
        );
    }
}

#[test]
fn relative_url_in_a_path_manifest() {
    let plain = "/repo/dist/p.json";
    for (manifest, url, want) in [
        (plain, "a.tar", "/repo/dist/a.tar"),
        (plain, "x/y/a.tar", "/repo/dist/x/y/a.tar"),
        (plain, "../x/a.tar", "/repo/x/a.tar"),
        (plain, "../../../a.tar", "/a.tar"),
        (plain, "/a.tar", "/a.tar"),
        (plain, "a%20b.tar", "/repo/dist/a b.tar"),
        (plain, "a b.tar", "/repo/dist/a b.tar"),
        (plain, "a.tar?x=1", "/repo/dist/a.tar"),
        ("/repo/dev/../dist/p.json", "a.tar", "/repo/dist/a.tar"),
        ("/repo/dev/../p.json", "../a.tar", "/a.tar"),
        // Characters that have a meaning in a url are part of a directory's
        // name here.
        ("/r e/a%20b?c#d/p.json", "a.tar", "/r e/a%20b?c#d/a.tar"),
        (
            "/repo/\u{e9}/p.json",
            "\u{e9}.tar",
            "/repo/\u{e9}/\u{e9}.tar",
        ),
    ] {
        let base = ManifestBase::Path(PathBuf::from(manifest));
        assert_eq!(
            resolve(url, &base).as_deref(),
            Ok(want),
            "{url} at {base:?}"
        );
        let absolute = resolve("https://h/a", &base);
        assert_eq!(absolute.as_deref(), Ok("https://h/a"), "{base:?}");
    }
    let base = ManifestBase::Path(PathBuf::from(plain));
    assert!(resolve("//host/a.tar", &base).is_err(), "no such file");
}

#[test]
fn absolute_urls() {
    for (url, want) in [
        ("https://h/a.tar", "https://h/a.tar"),
        ("http://h/a.tar", "http://h/a.tar"),
        ("HTTPS://H/a.tar", "https://h/a.tar"),
        ("https://u:pw@h/a?sig=x", "https://u:pw@h/a?sig=x"),
    ] {
        assert_eq!(resolve(url, &url_base()).as_deref(), Ok(want), "{url}");
    }
    for (url, scheme) in [
        ("ftp://u:s3cret@h/a", "ftp"),
        ("ST://bucket/a?sig=s3cret", "st"),
    ] {
        assert_eq!(
            check_url(url),
            Err(format!(
                "scheme \"{scheme}\" is not known to this heph; upgrade heph"
            )),
            "{url}"
        );
    }
}

/// The message names the asset and never quotes the url, because nothing says
/// which part of a malformed url is the secret.
#[test]
fn malformed_urls_are_refused_unquoted() {
    for url in [
        "",
        "file:///a.tar",
        "c:/x",
        "https://",
        "https://h:port/a",
        "https://u:s3cret?w@h/a",
        "https://u:s3cret#w@h/a",
        // An absolute url without its scheme, not a file name.
        "me:s3cret@h/a",
        "ghp_x:s3cret@h/a",
        "s3cret@h/a",
        "ghp_x?s3cret@h/a",
        "h_1:80/a",
    ] {
        let m = parse(&with(base(), "/assets/src/0/url", json!(url))).unwrap();
        let want = pre(
            "asset src url is not valid; write an https url, or a path relative to the manifest",
        );
        let at_load = m.select_startup(&Platform::host(), &url_base());
        assert_eq!(at_load.unwrap_err().to_string(), want, "{url:?}");
        let at_publish = m.check_publishable(None);
        assert_eq!(at_publish.unwrap_err().to_string(), want, "{url:?}");
    }
}

#[test]
fn labels_and_warnings_hide_secrets() {
    let pinned = ManifestBase::Url("https://u:s3cret@h/rel/p.json?t=s3cret".into());
    for (url, shown) in [
        ("a.tar", "https://h/rel/a.tar"),
        ("a.tar?sig=s3cret#s3cret", "https://h/rel/a.tar"),
        ("//me:s3cret@cdn/a.tar", "https://cdn/a.tar"),
        ("http://me:s3cret@cdn/a.tar?sig=s3cret", "http://cdn/a.tar"),
    ] {
        let m = parse(&with(base(), "/assets/src/0/url", json!(url))).unwrap();
        let s = m.select_startup(&Platform::host(), &pinned).unwrap();
        assert_eq!(s[0].label(), format!("asset src ({shown})"));
        let warnings: Vec<String> = m
            .check_publishable(Some(&pinned))
            .unwrap()
            .iter()
            .map(ToString::to_string)
            .collect();
        let want = pre(&format!(
            "asset src url \"{shown}\" uses plain http; publish it over https"
        ));
        let want = url.starts_with("http:").then(|| format!("warning: {want}"));
        assert_eq!(warnings, Vec::from_iter(want), "{url}");
    }
}

/// A url is checked on the variant this platform selects, and on every one
/// before publishing.
#[test]
fn url_checked_on_selected_variant() {
    let mut v = native();
    v["assets"]["lib"][0]["url"] = json!("ftp://b/a");
    v["assets"]["protoc"] = json!([
        {"os": "darwin", "arch": "arm64", "checksum": SUM, "url": "c:/x"},
        {"os": "linux", "arch": "amd64", "checksum": SUM, "url": "ok"}
    ]);
    let m = parse(&v).unwrap();
    let linux = Platform::new("linux", "amd64");
    m.select_startup(&linux, &url_base()).unwrap();
    m.select_asset("protoc", &linux, &url_base()).unwrap();
    let darwin = Platform::new("darwin", "arm64");
    let e = m.select_startup(&darwin, &url_base()).unwrap_err();
    assert_eq!(
        e.to_string(),
        pre("asset lib url scheme \"ftp\" is not known to this heph; upgrade heph")
    );
    assert!(m.select_asset("protoc", &darwin, &url_base()).is_err());
    assert!(m.check_publishable(None).is_err());
}

/// A mirror of a release directory has the same manifest bytes, so one parsed
/// manifest has to resolve against each base.
#[test]
fn same_bytes_under_two_bases() {
    let m = parse(&base()).unwrap();
    for (pinned, want) in [
        ("https://a/r/p.json", "https://a/r/x.tar.zst"),
        ("https://b/m/n/p.json", "https://b/m/n/x.tar.zst"),
    ] {
        let s = m
            .select_startup(&Platform::host(), &ManifestBase::Url(pinned.into()))
            .unwrap();
        assert_eq!(s[0].label(), format!("asset src ({want})"));
    }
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
            "hosts": "lib",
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
        // A key that differs from a known one only in case is unknown too.
        v["entries"]["Functions"] = value.clone();
        let m = parse(&v).unwrap_or_else(|e| panic!("{value}: {e}"));
        assert_eq!(m.skipped_entries, ["Functions", "widgets"], "{value}");
        assert_eq!(m.entries, without.entries, "{value}");
        assert_eq!(m.startup_assets(), without.startup_assets(), "{value}");
    }
    // A skipped entry does not hide an error in another one.
    let mut v = with(base(), "/entries/widgets", json!("src/w"));
    v["entries"]["functions"] = json!("nope/f");
    assert!(parse(&v).is_err());
}

/// An unknown key is skipped whatever its value is, in the default host and in
/// an entry's own host. Two entries on one host that give it different urls
/// still run on one host.
#[test]
fn unknown_host_keys_are_skipped() {
    for value in [json!(null), json!("a"), json!([1, {"name": 2}])] {
        let own = |url: &str| {
            json!({
                "host": {"name": "h.d", "requires": 1, "url": url, "later": value},
                "path": "src/a"
            })
        };
        let mut v = with(base(), "/host/Name", value.clone());
        v["host"]["later"] = value.clone();
        v["entries"]["drivers"] = own("https://h/a.json");
        v["entries"]["hooks"] = own("https://h/b.json");
        let m = parse(&v).unwrap_or_else(|e| panic!("{value}: {e}"));
        let skipped: Vec<_> = m.skipped_host_keys().into_iter().collect();
        assert_eq!(
            skipped,
            [
                ("buildfile.starlark", "Name"),
                ("buildfile.starlark", "later"),
                ("h.d", "later")
            ]
        );
        assert_eq!(m.hosts().len(), 2);
        let known = m.host.expect("a host");
        assert_eq!(
            (&*known.name, known.requires),
            ("buildfile.starlark", json!(1))
        );
    }
    // A misspelled `requires` is skipped, so the host has none.
    let host = json!({"name": "h.d", "require": 1});
    assert_eq!(
        err(&with(base(), "/host", host)),
        pre("host h.d has no requires")
    );
}

/// A message advises only a url that `add` could take, without its secrets.
#[test]
fn host_urls_are_advice() {
    for (url, want) in [
        (json!(null), None),
        (json!("https://h/p.json"), Some("https://h/p.json")),
        (json!("http://h/p.json"), Some("http://h/p.json")),
        (
            json!("https://u:s3cr3t@h/p.json?tok=s3cr3t"),
            Some("https://h/p.json"),
        ),
        (
            json!("https://h/a b\n\u{1b}[2J.json"),
            Some("https://h/a%20b%1B[2J.json"),
        ),
        (json!(""), None),
        (json!("p.json"), None),
        (json!("tok:s3cr3t@h/p.json"), None),
        (json!("file:///p.json"), None),
        (json!("later://h/p.json"), None),
        (json!("https://"), None),
    ] {
        let m = parse(&with(base(), "/host/url", url.clone()));
        let m = m.unwrap_or_else(|e| panic!("{url}: {e}"));
        assert_eq!(
            m.host.as_ref().expect("a host").url.as_deref(),
            url.as_str()
        );
        let hosts = m.hosts();
        assert_eq!(hosts[0].advised_url().as_deref(), want, "{url}");
    }
}

#[test]
fn host_names() {
    let on = |name: &str| with(base(), "/host/name", json!(name));
    for name in ["wasm.module", "was.module", "_a.b2", "core.module"] {
        let m = parse(&on(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(m.hosts()[0].host.name, name);
    }
    for name in [
        "",
        ".",
        "wasm",
        "wasm.",
        ".module",
        "wasm.module.x",
        "wasm..x",
        "Wasm.module",
        "wasm.mod-ule",
        "wasm.module ",
        "wasm.m\n",
    ] {
        let want = format!(
            "entries.functions runs on host \"{}\", which is not the name of a host; a host is \
             <plugin>.<name>",
            name.escape_default()
        );
        assert_eq!(err(&on(name)), pre(&want));
    }
}

/// The plugin loads whatever its description says, and the description is shown
/// on one line.
#[test]
fn a_description_is_shown_as_text() {
    let long = "é".repeat(200);
    let cut = format!("{}…", "é".repeat(98));
    for (text, want) in [
        ("", None),
        (" \n", None),
        ("A proof of concept", Some("A proof of concept")),
        ("one\ntwo\tthree\r\n", Some("one\\ntwo\\tthree")),
        ("a\u{1b}[2Jb\u{202e}c", Some("a\\x1b[2Jb\\u{202e}c")),
        (&long, Some(&*cut)),
    ] {
        let m = parse(&with(base(), "/description", json!(text)));
        let m = m.unwrap_or_else(|e| panic!("{text:?}: {e}"));
        assert_eq!(m.description.as_deref(), Some(text));
        assert_eq!(m.shown_description().as_deref(), want, "{text:?}");
    }
    assert_eq!(parse(&base()).expect("none").shown_description(), None);
}

/// A host gets the `requires` exactly as the manifest has it, on the default
/// host and on an entry's own. Only `null` counts as left out, and is refused.
#[test]
fn requires_is_passed_as_it_is() {
    let nested = (0..100).fold(json!(1), |inner, _| json!([inner]));
    for requires in [
        json!(""),
        json!(9_007_199_254_740_993_u64),
        json!(u64::MAX),
        json!(1.0),
        json!(false),
        json!({"é\u{0}": "日本", "url": 1, "name": null}),
        nested,
    ] {
        let mut v = with(base(), "/host/requires", requires.clone());
        v["entries"]["drivers"] =
            json!({"host": {"name": "h.d", "requires": requires}, "path": "src/a"});
        let m = parse(&v).unwrap_or_else(|e| panic!("{requires}: {e}"));
        for group in m.hosts() {
            assert_eq!(group.host.requires, requires);
            assert_eq!(group.host.requires.to_string(), requires.to_string());
        }
    }
    // The largest `requires` that a manifest can hold.
    let empty = with(base(), "/host/requires", json!("")).to_string().len();
    let text = json!("x".repeat(MAX_MANIFEST_BYTES - empty));
    let v = with(base(), "/host/requires", text.clone());
    assert_eq!(v.to_string().len(), MAX_MANIFEST_BYTES);
    assert_eq!(
        parse(&v).expect("at the cap").hosts()[0].host.requires,
        text
    );

    assert_eq!(
        err(&with(base(), "/host/requires", json!(null))),
        pre("host buildfile.starlark has no requires")
    );
}

/// Every field that format 1 has, as published. If a change makes this test
/// fail, heph can no longer read manifests that are already released.
#[test]
fn format_1_is_read_forever() {
    let text = r#"{
      "manifest": 1, "name": "go", "version": "0.42.0", "description": "Go",
      "host": {"name": "core.native", "url": "https://h/p.json",
               "requires": {"protocol": [1, 14], "needs": ["runtime_read"], "later": {"a": 1}}},
      "entries": {
        "providers": "lib", "drivers": "lib", "hooks": "lib", "runners": "lib",
        "presenters": "lib", "sources": "lib", "cache_backends": "lib", "hosts": "lib",
        "functions": {"host": {"name": "buildfile.starlark", "requires": 1}, "path": "src/f.star"}
      },
      "assets": {
        "lib": [{"os": "linux", "arch": "amd64", "encoding": "zstd", "executable": true,
                 "url": "lib.so.zst", "checksum": "SUM"}],
        "src": [{"url": "src.tar.zst", "checksum": "SUM", "encoding": "tar+zstd"}]
      }
    }"#
    .replace("SUM", SUM);
    let m = parse_manifest_bytes(text.as_bytes(), SRC, ManifestOrigin::Url).expect("format 1");
    assert_eq!((&*m.name, &*m.version), ("go", "0.42.0"));
    let kinds: Vec<EntryKind> = m.entries.iter().map(|e| e.kind).collect();
    assert_eq!(kinds, EntryKind::ALL);
    let on = |name: &str| {
        let mut hosts = m.hosts().into_iter();
        let group = hosts.find(|group| group.host.name == name);
        let group = group.expect("the host");
        (group.host.requires.clone(), group.entries.len())
    };
    // `requires` stays as written, because only the host reads what is in it.
    let native = json!({"protocol": [1, 14], "needs": ["runtime_read"], "later": {"a": 1}});
    assert_eq!(on("core.native"), (native, 8));
    assert_eq!(on("buildfile.starlark"), (json!(1), 1));
    let lib = m.assets["lib"].variants().next().expect("a variant");
    assert!(
        matches!(&lib.source, VariantSource::Url { url, encoding, .. }
        if url == "lib.so.zst" && encoding == "zstd")
    );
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
