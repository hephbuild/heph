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

fn err_raw(s: &str) -> String {
    parse_manifest_bytes(s.as_bytes(), SRC, ManifestOrigin::Url)
        .expect_err("manifest should be refused")
        .to_string()
}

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

/// A native plugin `go` with a per-platform `lib` (no linux/arm64).
fn native() -> serde_json::Value {
    json!({
        "manifest": 1, "name": "go", "version": "0.42.0",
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

fn with(mut v: serde_json::Value, path: &[&str], value: serde_json::Value) -> serde_json::Value {
    let mut cur = &mut v;
    let (last, parents) = path.split_last().unwrap();
    for p in parents {
        cur = cur.get_mut(*p).unwrap();
    }
    cur.as_object_mut()
        .unwrap()
        .insert((*last).to_owned(), value);
    v
}

fn url_base() -> ManifestBase {
    ManifestBase::Url("https://h/rel/v1/p.json".to_owned())
}

const PLATFORMS: [(&str, &str); 3] = [("darwin", "arm64"), ("linux", "amd64"), ("linux", "arm64")];

#[test]
fn manifest_version_read_first() {
    assert_eq!(
        err_raw(r#"{"name": "go", "assets": {}}"#),
        format!("plugin manifest {SRC} has no format version; a manifest states \"manifest\": 1")
    );
    let e = parse_manifest_bytes(
        br#"{"manifest": 2, "wat": 1, "name": 3}"#,
        SRC,
        ManifestOrigin::Url,
    )
    .unwrap_err();
    assert_eq!(e.kind(), ManifestErrorKind::FormatTooNew);
    assert!(e.is_upgrade());
    assert_eq!(
        e.to_string(),
        format!("plugin manifest {SRC} is format 2; this heph reads up to 1; upgrade heph")
    );
}

/// A released manifest from before the format version, byte for byte: it stays
/// pinned in workspaces for good, so every later heph reads its name and its
/// version.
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
        assert_eq!(e.kind(), ManifestErrorKind::BuiltBeforeProtocol);
        assert_eq!(
            e.to_string(),
            format!(
                "plugin {name} v1.0.0-alpha-build.675.4635+g0a5ff686 (manifest {SRC}) was \
                 built before heph's plugin protocol. {help}"
            )
        );
    }
}

/// Of a manifest in that form only the name has to be there.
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
    // No plugin has this name; it is shown all the same, escaped.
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

/// The spec's `string_requires_is_built_before`: whatever the string, on the
/// default host or an entry's own.
#[test]
fn a_string_requires_is_from_before_the_protocol() {
    for requires in ["0.28.0", "99.0.0", "wat"] {
        let host = json!({"name": "core.native", "requires": requires});
        let mut own = native();
        own.as_object_mut().unwrap().remove("host");
        own["entries"] = json!({"drivers": {"host": host, "path": "lib"}});
        for v in [with(native(), &["host"], host.clone()), own] {
            let e = parse(&v).unwrap_err();
            assert_eq!(e.kind(), ManifestErrorKind::BuiltBeforeProtocol);
            assert_eq!(
                e.to_string(),
                format!(
                    "plugin \"go\" 0.42.0 (manifest {SRC}) was built before heph's plugin \
                     protocol. Use the URL of a release made for this heph."
                )
            );
        }
    }
    // It is `core.native` alone that once had a version there.
    let other = json!({"name": "wasm.module", "requires": "1.0"});
    parse(&with(base(), &["host"], other)).expect("another host's own format");
}

#[test]
fn manifest_strict() {
    for (path, field, hint) in [
        (vec![], "wat", ""),
        (
            vec!["host"],
            "config",
            "host has unknown field \"config\"; a host object holds exactly name and requires",
        ),
    ] {
        let mut keys = path.clone();
        keys.push(field);
        let msg = err(&with(base(), &keys, json!(1)));
        if path.is_empty() {
            assert_eq!(
                msg,
                format!(
                    "plugin \"x\" (manifest {SRC}) has unknown field \"wat\"; a format 1 manifest holds manifest, name, version, host, entries and assets"
                )
            );
        } else {
            assert_eq!(msg, pre(hint));
        }
    }
    let mut v = base();
    v["assets"]["src"][0]["path"] = json!("a");
    assert_eq!(
        err(&v),
        pre(
            "assets.src[0] has unknown field \"path\"; a variant holds url or local, checksum, os, arch, encoding and executable"
        )
    );
    let mut v = base();
    v["entries"]["functions"] = json!({"host": starlark(), "path": "src/f.star", "args": 1});
    assert_eq!(
        err(&v),
        pre(
            "entries.functions has unknown field \"args\"; an entry object holds exactly host and path"
        )
    );

    assert_eq!(
        err(&with(base(), &["manifest"], json!("1"))),
        format!(
            "plugin manifest {SRC}: manifest is the string \"1\"; the format version is a number, 1"
        )
    );
    let mut v = base();
    v.as_object_mut().unwrap().remove("host");
    assert_eq!(
        err(&v),
        pre(
            "entries.functions is a plain path, but the manifest has no host; add a top-level host, or give the entry its own"
        )
    );

    // Over 1 MiB, enforced while the input streams.
    let mut big = base().to_string().into_bytes();
    big.truncate(big.len() - 1);
    big.extend(std::iter::repeat_n(b' ', MAX_MANIFEST_BYTES));
    big.push(b'}');
    let e = parse_manifest(std::io::Cursor::new(big), SRC, ManifestOrigin::Url).unwrap_err();
    assert_eq!(e.kind(), ManifestErrorKind::TooLarge);
    assert_eq!(
        e.to_string(),
        format!("plugin manifest {SRC} is over 1 MiB; a manifest holds at most 1,048,576 bytes")
    );
    // A lone surrogate escape is refused at parse.
    assert_eq!(
        parse_manifest_bytes(
            br#"{"manifest": 1, "name": "\ud800"}"#,
            SRC,
            ManifestOrigin::Url
        )
        .unwrap_err()
        .kind(),
        ManifestErrorKind::Json
    );
}

#[test]
fn checksum_syntax() {
    let ok = format!("sha256:{}", "a1".repeat(32));
    let mut v = base();
    v["assets"]["src"][0]["checksum"] = json!(ok);
    parse(&v).unwrap();
    for bad in [
        format!("sha256:{}", "A1".repeat(32)),
        format!("sha256:{}", "a".repeat(63)),
        format!("sha256:{}", "a".repeat(65)),
        "a".repeat(64),
        format!("md5:{}", "a".repeat(32)),
        format!("sha512:{}", "a".repeat(128)),
        String::new(),
    ] {
        let mut v = base();
        v["assets"]["src"][0]["checksum"] = json!(bad);
        assert_eq!(
            err(&v),
            pre(&format!(
                "assets.src[0].checksum \"{bad}\" is not sha256: followed by 64 lowercase hex digits"
            ))
        );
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
    assert_eq!(
        Platform::from_rust("macos", "aarch64"),
        Platform::new("darwin", "arm64")
    );
    assert_eq!(
        Platform::from_rust("linux", "x86_64"),
        Platform::new("linux", "amd64")
    );
    assert_eq!(
        Platform::from_rust("linux", "aarch64"),
        Platform::new("linux", "arm64")
    );
    // os without arch.
    let mut v = native();
    v["assets"]["lib"][0]
        .as_object_mut()
        .unwrap()
        .remove("arch");
    assert_eq!(
        err(&v).replace("\"x\"", "\"go\""),
        format!(
            "plugin \"go\" (manifest {SRC}): assets.lib[0] has os but no arch; a platform variant states both"
        )
    );
    // Order of assets and variants does not matter.
    let mut v = native();
    let lib = v["assets"]["lib"].as_array_mut().unwrap();
    lib.reverse();
    assert_eq!(parse(&v).unwrap(), m);
    // freebsd beside the known ones: parsed, skipped, refused by check.
    let mut v = native();
    v["assets"]["lib"]
        .as_array_mut()
        .unwrap()
        .push(json!({"os": "freebsd", "arch": "amd64", "checksum": SUM, "url": "f"}));
    let m2 = parse(&v).unwrap();
    assert!(
        m2.assets["lib"]
            .select(&Platform::new("freebsd", "amd64"))
            .is_none()
    );
    assert_eq!(
        m2.check_publishable(None).unwrap_err().kind(),
        ManifestErrorKind::Publish
    );
    // aarch64: parsed, never selected; check names arm64.
    let mut v = native();
    v["assets"]["lib"]
        .as_array_mut()
        .unwrap()
        .push(json!({"os": "linux", "arch": "aarch64", "checksum": SUM, "url": "a"}));
    let m3 = parse(&v).unwrap();
    assert!(
        m3.assets["lib"]
            .select(&Platform::new("linux", "arm64"))
            .is_none()
    );
    assert!(
        m3.check_publishable(None)
            .unwrap_err()
            .to_string()
            .contains("use amd64 or arm64")
    );
    for (field, bad) in [("os", "Linux"), ("os", ""), ("arch", "arm 64")] {
        let mut v = native();
        v["assets"]["lib"][0][field] = json!(bad);
        assert!(err(&v).contains("is not a platform name"), "{field}={bad}");
    }
    // tar+xz: parsed; refused on the selected variant only; TAR refused at parse.
    let mut v = native();
    v["assets"]["protoc"][0]["encoding"] = json!("tar+xz");
    let m4 = parse(&v).unwrap();
    let e = m4
        .select_asset("protoc", &Platform::new("darwin", "arm64"), &url_base())
        .unwrap_err();
    assert_eq!(e.kind(), ManifestErrorKind::UnknownEncoding);
    assert_eq!(
        e.to_string(),
        format!(
            "plugin \"go\" (manifest {SRC}): asset protoc encoding \"tar+xz\" is not known to this heph; upgrade heph"
        )
    );
    assert_eq!(
        m4.check_publishable(None).unwrap_err().kind(),
        ManifestErrorKind::Publish
    );
    v["assets"]["protoc"][0]["encoding"] = json!("TAR");
    assert!(err(&v).contains("is not an encoding name"));
}

#[test]
fn startup_asset_missing_variant_at_load() {
    // A platform-less start-up asset on another host does not hide `lib`'s gap.
    let mut v = native();
    v["entries"] =
        json!({"drivers": "lib", "functions": {"host": starlark(), "path": "star/f.star"}});
    v["assets"]["star"] = json!([{"url": "s.tar", "encoding": "tar", "checksum": SUM}]);
    let m = parse(&v).unwrap();
    for (os, arch) in PLATFORMS {
        let p = Platform::new(os, arch);
        let r = m.select_startup(&p, &url_base());
        if (os, arch) == ("linux", "arm64") {
            let e = r.unwrap_err();
            assert_eq!(e.kind(), ManifestErrorKind::MissingVariant);
            assert_eq!(
                e.to_string(),
                format!("plugin \"go\" 0.42.0 (manifest {SRC}) has no asset lib for linux/arm64")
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
        "plugin \"go\" has no asset protoc for linux/amd64"
    );
}

#[test]
fn asset_variants_parse() {
    let v1 = json!({"os": "linux", "arch": "amd64", "checksum": SUM, "url": "a"});
    let any = json!({"checksum": SUM, "url": "b", "encoding": "tar"});
    for (variants, want) in [
        (
            json!([v1, v1]),
            "asset src has two variants for linux/amd64; list at most one per platform",
        ),
        (
            json!([v1, any]),
            "asset src mixes a variant with no os and arch with per-platform variants; list one variant for every platform, or one per platform",
        ),
        (
            json!([]),
            "asset src has no variants; list one for every platform, or one per platform",
        ),
        (
            json!([any, any]),
            "asset src has 2 variants with no os and arch; list exactly one, or one per platform",
        ),
        (
            json!([v1, {"os": "linux", "arch": "arm64", "checksum": SUM, "url": "c", "encoding": "zip"}]),
            "asset src mixes file and archive encodings across its variants",
        ),
    ] {
        let mut v = base();
        v["assets"]["src"] = variants;
        assert_eq!(err(&v), pre(want));
    }
    let mut v = base();
    v["assets"]["src"][0]["executable"] = json!(true);
    assert_eq!(
        err(&v),
        pre(
            "assets.src[0] has executable with the archive encoding \"tar+zstd\"; an archive's entries carry their own modes"
        )
    );
}

#[test]
fn asset_name_grammar() {
    let n64 = "a".repeat(64);
    for ok in ["lib", "protoc", "go-1.23.tar", n64.as_str()] {
        let mut v = base();
        v["assets"][ok] = json!([{"url": "y", "checksum": SUM}]);
        parse(&v).unwrap_or_else(|e| panic!("{ok}: {e}"));
    }
    let n65 = "a".repeat(65);
    for bad in ["Lib", ".x", "-x", "a/b", "", "\u{e9}", n65.as_str()] {
        let mut v = base();
        v["assets"][bad] = json!([{"url": "y", "checksum": SUM}]);
        assert_eq!(
            err(&v),
            pre(&format!(
                "asset name \"{}\" is not valid; an asset name matches [a-z0-9][a-z0-9._-]* and holds at most 64 bytes",
                bad.escape_default()
            ))
        );
    }
}

#[test]
fn asset_count_and_concurrency() {
    let mut v = base();
    for i in 0..1000 {
        v["assets"][format!("a{i}")] = json!([{"url": "y", "checksum": SUM}]);
    }
    assert_eq!(
        err(&v),
        format!("plugin \"x\" (manifest {SRC}) lists 1,001 assets; a manifest lists at most 1,000")
    );
}

fn local_manifest() -> serde_json::Value {
    with(base(), &["assets"], json!({"src": [{"local": "."}]}))
}

#[test]
fn local_in_url_manifest_refused() {
    let v = local_manifest();
    let e = parse_with(&v, ManifestOrigin::Url).unwrap_err();
    assert_eq!(e.kind(), ManifestErrorKind::LocalInUrlManifest);
    assert_eq!(
        e.to_string(),
        format!(
            "plugin \"x\" (manifest {SRC}) has a local asset, but the manifest was fetched from a URL; local assets are for path: manifests only"
        )
    );
    let m = parse_with(&v, ManifestOrigin::Path).unwrap();
    let base = ManifestBase::Path(PathBuf::from("/repo/dev/p.json"));
    let s = m
        .select_startup(&Platform::new("linux", "amd64"), &base)
        .unwrap();
    assert_eq!(
        s[0].source,
        ResolvedSource::Local {
            written: ".".into(),
            path: PathBuf::from("/repo/dev")
        }
    );
    // A local path stays inside the manifest's directory (I19).
    for bad in ["../..", "a/../../b", "/abs", "", "a//b", "a\0b"] {
        let e = parse_with(&base_local(bad), ManifestOrigin::Path).unwrap_err();
        assert_eq!(e.kind(), ManifestErrorKind::LocalPath, "{bad:?}");
    }
}

fn base_local(path: &str) -> serde_json::Value {
    with(base(), &["assets"], json!({"src": [{"local": path}]}))
}

#[test]
fn mixed_url_and_local_refused() {
    let mut v = local_manifest();
    v["assets"]["lib"] = json!([{"url": "y", "checksum": SUM}]);
    assert_eq!(
        parse_with(&v, ManifestOrigin::Path)
            .unwrap_err()
            .to_string(),
        format!(
            "plugin \"x\" (manifest {SRC}) mixes url and local assets; a manifest's assets are all url or all local"
        )
    );
}

#[test]
fn manifest_dependencies_refused_in_v1() {
    assert_eq!(
        err(&with(base(), &["dependencies"], json!({}))),
        format!(
            "plugin \"x\" (manifest {SRC}) has unknown field \"dependencies\"; a format 1 manifest holds manifest, name, version, host, entries and assets"
        )
    );
}

#[test]
fn entries_parse_refusals() {
    let mut v = base();
    v["entries"]["functions"] = json!("src");
    v["assets"]["lib"] = json!([{"url": "l", "checksum": SUM}]);
    assert_eq!(
        err(&v),
        pre("entries.functions names src, an archive asset; name a file inside it, src/<relpath>")
    );
    v["entries"]["functions"] = json!("lib/x");
    assert_eq!(
        err(&v),
        pre("entries.functions names lib/x, but lib is a file asset; name it lib")
    );
    v["entries"]["functions"] = json!("srcs/x");
    assert_eq!(
        err(&v),
        pre("entries.functions names asset \"srcs\", which the manifest does not list")
    );
    for bad in ["../x", "/abs", "a//b", "./a", "", "src/\0", "src/a\\b"] {
        v["entries"]["functions"] = json!(bad);
        assert_eq!(
            parse(&v).unwrap_err().kind(),
            ManifestErrorKind::EntryPath,
            "{bad:?}"
        );
    }
    v["entries"]["functions"] = json!(format!("src/{}", "a".repeat(256)));
    assert!(err(&v).contains("256-byte component"));
    v["entries"]["functions"] = json!(format!("src/{}", "a/".repeat(511)));
    assert!(err(&v).contains("a plugin path holds at most 1,024"));
}

#[test]
fn manifest_duplicate_keys_refused() {
    let s = r#"{"manifest": 1, "name": "x", "version": "1", "host": {"name": "h.s", "requires": 1},
        "entries": {"functions": "src/a", "functions": "src/b"},
        "assets": {"src": [{"url": "a", "encoding": "tar", "checksum": "SUM"}]}}"#
        .replace("SUM", SUM);
    assert_eq!(err_raw(&s), pre("entries lists \"functions\" twice"));
    let s = r#"{"manifest": 1, "name": "x", "version": "1", "host": {"name": "h.s", "requires": 1},
        "entries": {"functions": "lib"},
        "assets": {"lib": [{"url": "a", "checksum": "SUM"}], "lib": [{"url": "b", "checksum": "SUM"}]}}"#
        .replace("SUM", SUM);
    assert_eq!(err_raw(&s), pre("assets lists \"lib\" twice"));
}

#[test]
fn asset_field_combinations() {
    for (variant, origin, want) in [
        (
            json!({"url": "a", "local": "b", "checksum": SUM}),
            ManifestOrigin::Path,
            "assets.src[0] has both url and local; a variant has exactly one",
        ),
        (
            json!({"checksum": SUM}),
            ManifestOrigin::Path,
            "assets.src[0] has neither url nor local; a variant has exactly one",
        ),
        (
            json!({"url": "a"}),
            ManifestOrigin::Url,
            "assets.src[0] has a url but no checksum; a url variant states sha256:<64 lowercase hex> of its bytes",
        ),
        (
            json!({"local": "a", "checksum": SUM}),
            ManifestOrigin::Path,
            "assets.src[0] has a checksum on a local variant; a local asset is used in place, with no checksum",
        ),
        (
            json!({"local": "a", "encoding": "tar"}),
            ManifestOrigin::Path,
            "assets.src[0] has an encoding on a local variant; a local file or directory is used as it is",
        ),
        (
            json!({"local": "a", "executable": true}),
            ManifestOrigin::Path,
            "assets.src[0] has executable on a local variant; a local file keeps its own mode",
        ),
    ] {
        let v = with(base(), &["assets"], json!({"src": [variant]}));
        assert_eq!(parse_with(&v, origin).unwrap_err().to_string(), pre(want));
    }
}

#[test]
fn native_entries_one_asset() {
    let mut v = native();
    v["entries"]["functions"] = json!("lib2");
    v["assets"]["lib2"] = json!([{"url": "l2", "checksum": SUM}]);
    assert_eq!(
        err(&v),
        format!(
            "plugin \"go\" (manifest {SRC}): core.native loads one library; entries.drivers names lib and entries.functions names lib2"
        )
    );
}

/// Every component kind a plugin can return is an `entries` key, the
/// credential and cache-backend kinds included, so a library that serves
/// them can list exactly what it returns.
#[test]
fn entries_every_component_kind() {
    let mut v = native();
    v["entries"] = json!({
        "cache_backends": "lib",
        "sources": "lib",
        "presenters": "lib",
        "runners": "lib",
        "hooks": "lib",
        "functions": "lib",
        "drivers": "lib",
        "providers": "lib"
    });
    let m = parse(&v).expect("every kind parses");
    let kinds: Vec<EntryKind> = m.entries.iter().map(|e| e.kind).collect();
    assert_eq!(kinds, EntryKind::ALL);
    for kind in EntryKind::ALL {
        assert_eq!(EntryKind::from_key(kind.key()), Some(kind));
    }
    assert_eq!(
        EntryKind::ALL.map(EntryKind::key)[5..],
        ["presenters", "sources", "cache_backends"]
    );
}

#[test]
fn plugin_name_reserved() {
    for name in ["plugin", "core"] {
        let e = parse(&with(base(), &["name"], json!(name))).unwrap_err();
        assert_eq!(e.kind(), ManifestErrorKind::Name);
        assert!(
            e.to_string().starts_with(&format!(
                "plugin manifest {SRC}: plugin name \"{name}\" is reserved"
            )),
            "{e}"
        );
    }
    assert!(!hplugin::function::STATIC_NAMESPACES.contains(&"plugin"));
}

#[test]
fn reserved_name_heph() {
    let e = parse(&with(base(), &["name"], json!("heph"))).unwrap_err();
    assert_eq!(e.kind(), ManifestErrorKind::Name);
    assert!(crate::engine::engine::validate_plugin_name("heph").is_err());
    assert!(!hplugin::function::STATIC_NAMESPACES.contains(&"heph"));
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
fn entry_host_parse_refusals() {
    let mut v = native();
    v["entries"] = json!({"functions": {"host": starlark(), "path": "lib"}});
    assert_eq!(
        err(&v),
        "plugin \"go\" (manifest m.json): host core.native runs no entry; remove it, or write an entry as a plain path"
    );
    for (entry, want) in [
        (
            json!({"path": "lib"}),
            "entries.functions has no host; an entry object holds exactly host and path",
        ),
        (
            json!({"host": starlark()}),
            "entries.functions has no path; an entry object holds exactly host and path",
        ),
    ] {
        let mut v = native();
        v["entries"]["functions"] = entry;
        assert_eq!(err(&v), format!("plugin \"go\" (manifest {SRC}): {want}"));
    }
    // Own vs own.
    let mut v = native();
    v.as_object_mut().unwrap().remove("host");
    v["entries"] = json!({
        "drivers": {"host": {"name": "core.native", "requires": {"protocol": [1, 1]}}, "path": "lib"},
        "functions": {"host": {"name": "core.native", "requires": {"protocol": [1, 2]}}, "path": "lib"}
    });
    assert_eq!(
        err(&v),
        format!(
            "plugin \"go\" (manifest {SRC}): entries.drivers and entries.functions both run on core.native with different requires, {{\"protocol\":[1,1]}} and {{\"protocol\":[1,2]}}; entries on one host state one requires"
        )
    );
    // Default vs own: the redundant-default check (step 4) comes first.
    let mut v = native();
    v["entries"]["functions"] =
        json!({"host": {"name": "core.native", "requires": {"protocol": [1, 2]}}, "path": "lib"});
    assert_eq!(parse(&v).unwrap_err().kind(), ManifestErrorKind::EntryForm);
}

#[test]
fn entry_parse_precedence() {
    // Step 3 (name) before step 4 (no host).
    let mut v = with(base(), &["name"], json!("Bad"));
    v.as_object_mut().unwrap().remove("host");
    assert_eq!(parse(&v).unwrap_err().kind(), ManifestErrorKind::Name);
    // Step 4 (no host) before step 6 (unknown asset).
    let mut v = base();
    v.as_object_mut().unwrap().remove("host");
    v["entries"]["functions"] = json!("nope/x");
    assert_eq!(parse(&v).unwrap_err().kind(), ManifestErrorKind::EntryForm);
    // Step 5 (requires) before step 6 (paths).
    let mut v = base();
    v["entries"]["drivers"] = json!({"host": {"name": "h.d", "requires": 1}, "path": "nope"});
    v["entries"]["hooks"] = json!({"host": {"name": "h.d", "requires": 2}, "path": "nope"});
    assert_eq!(
        parse(&v).unwrap_err().kind(),
        ManifestErrorKind::RequiresConflict
    );
    // Step 1 before step 2; step 2 before step 3.
    assert_eq!(
        parse(&with(base(), &["manifest"], json!(3)))
            .unwrap_err()
            .kind(),
        ManifestErrorKind::FormatTooNew
    );
    let v = with(with(base(), &["name"], json!("Bad")), &["wat"], json!(1));
    assert_eq!(parse(&v).unwrap_err().kind(), ManifestErrorKind::Shape);
}

#[test]
fn entry_requires_json_equality() {
    let mut v = base();
    v["entries"] = json!({
        "providers": {"host": {"name": "h.d", "requires": 1}, "path": "src/a"},
        "drivers": {"host": {"name": "h.d", "requires": 1.0}, "path": "src/a"},
        "functions": "src/f",
        "hooks": {"host": {"name": "h.d", "requires": 3}, "path": "src/a"}
    });
    for _ in 0..3 {
        assert_eq!(
            err(&v),
            pre(
                "entries.providers and entries.drivers both run on h.d with different requires, 1 and 1.0; entries on one host state one requires"
            )
        );
    }
}

#[test]
fn entry_redundant_default_host() {
    let mut v = native();
    v["entries"]["functions"] =
        json!({"host": {"name": "core.native", "requires": {"protocol": [1, 1]}}, "path": "lib"});
    assert_eq!(
        err(&v),
        format!(
            "plugin \"go\" (manifest {SRC}): entries.functions names host core.native, the manifest's default; write it as the plain path \"lib\""
        )
    );
}

#[test]
fn entry_value_and_host_shapes() {
    for (value, desc) in [
        (json!(1), "the number 1"),
        (json!([]), "an array"),
        (json!(true), "a boolean"),
        (json!(null), "null"),
    ] {
        let mut v = base();
        v["entries"]["functions"] = value;
        assert_eq!(
            err(&v),
            pre(&format!(
                "entries.functions is {desc}; an entry is a plugin path string or an object with host and path"
            ))
        );
    }
    let mut v = base();
    v["entries"]["functions"] = json!({"host": "buildfile.starlark", "path": "src/f"});
    assert_eq!(
        err(&v),
        pre(
            "entries.functions.host is the string \"buildfile.starlark\"; a host is an object with name and requires"
        )
    );
    v["host"] = json!("buildfile.starlark");
    assert_eq!(
        err(&v),
        pre(
            "host is the string \"buildfile.starlark\"; a host is an object with name and requires"
        )
    );
    for (missing, path) in [("requires", "host"), ("name", "host")] {
        let mut v = base();
        v["host"].as_object_mut().unwrap().remove(missing);
        assert_eq!(
            err(&v),
            pre(&format!(
                "{path} has no {missing}; a host object holds exactly name and requires"
            ))
        );
        let mut v = base();
        let mut h = starlark();
        h.as_object_mut().unwrap().remove(missing);
        v["entries"]["functions"] = json!({"host": h, "path": "src/f"});
        assert_eq!(
            err(&v),
            pre(&format!(
                "entries.functions.host has no {missing}; a host object holds exactly name and requires"
            ))
        );
    }
    let mut v = base();
    v["entries"] = json!({});
    assert_eq!(
        err(&v),
        pre("entries is empty; a plugin provides at least one kind")
    );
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
}

/// Every field that format 1 has, as published: a change that this test needs
/// shuts out manifests that are out there.
#[test]
fn format_1_is_read_forever() {
    let text = r#"{
      "manifest": 1, "name": "go", "version": "0.42.0",
      "host": {"name": "core.native",
               "requires": {"protocol": [1, 14], "needs": ["runtime_read"], "later": {"a": 1}}},
      "entries": {
        "providers": "lib", "drivers": "lib", "hooks": "lib", "runners": "lib",
        "presenters": "lib", "sources": "lib", "cache_backends": "lib",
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
    // As written: what is in it is the host's to read.
    let native = json!({"protocol": [1, 14], "needs": ["runtime_read"], "later": {"a": 1}});
    assert_eq!(on("core.native"), (native, 7));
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
    let mut v = base();
    v["entries"] = json!({"widgets": "src/w"});
    let m = parse(&v).expect("parses");
    assert_eq!(m.skipped_entries, ["widgets"]);
    assert!(m.host.is_some(), "the fixture has a default host");
    assert!(m.entries.is_empty() && m.hosts().is_empty());
    assert!(m.startup_assets().is_empty());
}

/// Skipping a key loosens nothing for the others: a key given twice, known
/// or not, and a wrong entry beside a skipped one are still refused.
#[test]
fn a_skipped_kind_hides_no_other_error() {
    let mut v = base();
    v["entries"]["widgets"] = json!("src/w");
    v["entries"]["functions"] = json!("nope/f");
    let e = parse(&v).expect_err("an entry naming no asset");
    assert_eq!(e.kind(), ManifestErrorKind::EntryPath, "{e}");

    let text = base()
        .to_string()
        .replacen("\"entries\":{", "\"entries\":{\"w\":1,\"w\":2,", 1);
    let e = parse_manifest_bytes(text.as_bytes(), SRC, ManifestOrigin::Url)
        .expect_err("a key given twice");
    assert_eq!(e.to_string(), pre("entries lists \"w\" twice"));
}

fn resolve(url: &str, base: &ManifestBase) -> Result<String, String> {
    resolve_url(url, base)
        .map(|s| match s {
            ResolvedSource::Url(u) => u.fetch_url().to_owned(),
            ResolvedSource::File { path, .. } | ResolvedSource::Local { path, .. } => {
                path.display().to_string()
            }
        })
        .map_err(|e| e.message("src", url))
}

#[test]
fn relative_url_resolution() {
    let b = url_base();
    for (url, want) in [
        ("a.tar.zst", "https://h/rel/v1/a.tar.zst"),
        ("./a.tar.zst", "https://h/rel/v1/a.tar.zst"),
        ("../v0/a.tar.zst", "https://h/rel/v0/a.tar.zst"),
        ("a/../b.tar", "https://h/rel/v1/b.tar"),
    ] {
        assert_eq!(resolve(url, &b).as_deref(), Ok(want), "{url}");
    }
    assert_eq!(
        resolve("../../../a", &b),
        Err("asset src url \"../../../a\" climbs above the root of https://h/rel/v1/p.json".into())
    );
    for url in ["p.json", "a/../p.json"] {
        assert_eq!(
            resolve(url, &b),
            Err(format!(
                "asset src url \"{url}\" resolves to the manifest itself (https://h/rel/v1/p.json); name the asset's own file"
            ))
        );
    }
    let u = |s: &str| ManifestBase::Url(s.to_owned());
    assert_eq!(
        resolve("a.tar", &u("https://h/p.json?token=x")).as_deref(),
        Ok("https://h/a.tar")
    );
    assert_eq!(
        resolve("a.tar", &u("https://u:pw@h/p.json")).as_deref(),
        Ok("https://u:pw@h/a.tar")
    );
    match resolve_url("a.tar", &u("https://u:pw@h/p.json")).unwrap() {
        ResolvedSource::Url(a) => assert_eq!(a.shown(), "https://h/a.tar"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        resolve("a", &u("https://[::1]:8080/p.json")).as_deref(),
        Ok("https://[::1]:8080/a")
    );
    assert_eq!(resolve("a", &u("https://h")).as_deref(), Ok("https://h/a"));
    let p = ManifestBase::Path(PathBuf::from("/repo/dist/p.json"));
    assert_eq!(resolve("a.tar", &p).as_deref(), Ok("/repo/dist/a.tar"));
    // Lexical, whatever a symlink at /repo/dist points to.
    assert_eq!(resolve("../x/a.tar", &p).as_deref(), Ok("/repo/x/a.tar"));
    assert_eq!(resolve("https://h/a", &p).as_deref(), Ok("https://h/a"));
    assert!(
        resolve("../../../a", &p)
            .unwrap_err()
            .contains("climbs above the root of /repo/dist/p.json")
    );
    assert!(
        resolve("p.json", &p)
            .unwrap_err()
            .contains("resolves to the manifest itself")
    );
}

#[test]
fn relative_url_grammar() {
    let long = "a".repeat(1025);
    let cases: &[(&str, &str)] = &[
        (
            "/a",
            "asset src url \"/a\" starts with \"/\"; write an absolute url, or a path relative to the manifest",
        ),
        (
            "//cdn.example/a",
            "asset src url \"//cdn.example/a\" starts with \"/\"; write an absolute url, or a path relative to the manifest",
        ),
        ("a//b", "asset src url \"a//b\" has an empty segment"),
        ("./", "asset src url \"./\" has an empty segment"),
        (".", "asset src url \".\" names a directory; name a file"),
        ("..", "asset src url \"..\" names a directory; name a file"),
        (
            "a/..",
            "asset src url \"a/..\" names a directory; name a file",
        ),
        ("", "asset src has an empty url"),
        (
            &long,
            "asset src url is 1,025 bytes; a url holds at most 1,024",
        ),
        (
            "HTTPS://h/a",
            "asset src url \"HTTPS://h/a\" has an uppercase scheme; write https",
        ),
        (
            "ftp://b/a",
            "asset src url scheme \"ftp\" is not known to this heph; upgrade heph",
        ),
    ];
    for (url, want) in cases {
        assert_eq!(
            check_url(url).unwrap_err().message("src", url),
            *want,
            "{url:?}"
        );
    }
    for (url, c) in [
        ("a b.tar", " "),
        ("\u{e9}.tar", "\\u{e9}"),
        ("%2e%2e/a", "%"),
        ("a%20b.tar", "%"),
        ("%00", "%"),
        ("a\\b.tar", "\\\\"),
        ("a\n.tar", "\\n"),
        ("\ta.tar", "\\t"),
        (" a.tar", " "),
    ] {
        assert_eq!(
            check_url(url).unwrap_err().message("src", url),
            format!(
                "asset src url \"{}\" holds \"{c}\"; a relative url holds only A-Z, a-z, 0-9, \".\", \"_\", \"~\", \"-\" and \"/\"",
                url.escape_default()
            ),
            "{url:?}"
        );
    }
    for url in ["https:a.tar", "https:/a", "c:/x", "1a:b"] {
        assert_eq!(
            check_url(url).unwrap_err().message("src", url),
            format!(
                "asset src url \"{url}\" is not a valid absolute url; write <scheme>://<host>/<path>, or a relative url without \":\""
            )
        );
    }
}

/// A url that is refused may be a misspelt one with a password or a token.
#[test]
fn a_malformed_url_is_shown_without_its_secrets() {
    for (url, shown, holds) in [
        ("a.tar#x", "a.tar", Some("#")),
        ("a.tar?token=s3cret", "a.tar", Some("?")),
        ("?token=s3cret", "<redacted>", Some("?")),
        ("a.tar?to=me@h&token=s3cret", "a.tar", Some("?")),
        ("\u{e9}.tar?token=s3cret", "\\u{e9}.tar", Some("\\u{e9}")),
        // A `?` or `#` in the password, and nothing says where that ends.
        ("me:s3cret?w@h", "<redacted>", None),
        ("me:s3cret#w@h/a.tar", "<redacted>", None),
        ("https:/me:s3cret?w@h/a.tar", "<redacted>", None),
        ("me:s3cret@h/a.tar", "h/a.tar", None),
        ("me:s3cret@h/\u{e9}?token=s3cret", "h/\\u{e9}", None),
        (
            "https:/me:s3cret@h/a.tar?token=s3cret",
            "https://h/a.tar",
            None,
        ),
        ("//me:s3cret@h/a.tar?token=s3cret", "h/a.tar", None),
    ] {
        let said = check_url(url).unwrap_err().message("src", url);
        assert!(
            said.starts_with(&format!("asset src url \"{shown}\" ")),
            "{url}: {said}"
        );
        if let Some(c) = holds {
            assert!(
                said.contains(&format!("\" holds \"{c}\";")),
                "{url}: {said}"
            );
        }
        assert!(!said.contains("s3cret"), "{said}");
    }
    assert_eq!(redact_url(""), "");
}

#[test]
fn url_checked_on_selected_variant() {
    let mut v = native();
    // Another platform's variant has a new scheme and a url outside the grammar.
    v["assets"]["lib"][0]["url"] = json!("ftp://b/a");
    v["assets"]["protoc"] = json!([
        {"os": "darwin", "arch": "arm64", "checksum": SUM, "url": "a b"},
        {"os": "linux", "arch": "amd64", "checksum": SUM, "url": "ok"}
    ]);
    let m = parse(&v).unwrap();
    let linux = Platform::new("linux", "amd64");
    m.select_startup(&linux, &url_base()).unwrap();
    m.select_asset("protoc", &linux, &url_base()).unwrap();
    let darwin = Platform::new("darwin", "arm64");
    let e = m.select_startup(&darwin, &url_base()).unwrap_err();
    assert_eq!(e.kind(), ManifestErrorKind::UnknownScheme);
    assert!(e.is_upgrade());
    assert_eq!(
        m.select_asset("protoc", &darwin, &url_base())
            .unwrap_err()
            .kind(),
        ManifestErrorKind::Url
    );
    assert!(m.check_publishable(None).is_err());
}

#[test]
fn url_messages_redact() {
    assert_eq!(
        redact_url("https://u:pw@h/a.tar?token=x"),
        "https://h/a.tar"
    );
    assert_eq!(redact_url("https://u:p?w@h/a"), "https://h/a");
    let mut v = base();
    v["assets"]["src"][0]["url"] = json!("http://u:pw@h/a.tar?token=x");
    let m = parse(&v).unwrap();
    let w = m.check_publishable(None).unwrap();
    assert_eq!(w.len(), 1);
    assert_eq!(
        w[0].to_string(),
        format!(
            "warning: plugin \"x\" (manifest {SRC}): asset src url \"http://h/a.tar\" uses plain http; publish it over https"
        )
    );
    let url = "HTTPS://u:pw@h/a?t=1";
    assert_eq!(
        check_url(url).unwrap_err().message("src", url),
        "asset src url \"HTTPS://h/a\" has an uppercase scheme; write https"
    );
    let b = ManifestBase::Url("https://u:pw@h/rel/p.json?t=1".into());
    assert_eq!(b.shown(), "https://h/rel/p.json");
    assert!(!resolve("../../a", &b).unwrap_err().contains("pw"));
    let s = m
        .select_startup(&Platform::new("linux", "amd64"), &b)
        .unwrap();
    assert_eq!(s[0].label(), "asset src (http://h/a.tar)");
    let m = parse(&base()).unwrap();
    let s = m
        .select_startup(&Platform::new("linux", "amd64"), &b)
        .unwrap();
    assert_eq!(
        s[0].label(),
        "asset src (x.tar.zst \u{2192} https://h/rel/x.tar.zst)"
    );
}

#[test]
fn resolved_urls_not_cached_by_checksum() {
    // The same bytes under two bases resolve against each base (the
    // engine half, a second engine fetching from the second base, is
    // the loader's).
    let m = parse(&base()).unwrap();
    let p = Platform::new("linux", "amd64");
    let a = m
        .select_startup(&p, &ManifestBase::Url("https://a/p.json".into()))
        .unwrap();
    let b = m
        .select_startup(&p, &ManifestBase::Url("https://b/p.json".into()))
        .unwrap();
    assert_ne!(a[0].source, b[0].source);
}

#[test]
fn plugin_path_grammar() {
    for bad in [
        "src/",
        "src/.",
        "src/..",
        "src//x",
        "src/a\\b",
        "src/a\u{1}b",
        "../x",
        ".a",
        "",
    ] {
        assert!(PluginPath::parse(bad).is_err(), "{bad:?}");
    }
    let p = PluginPath::parse("a/b/c").unwrap();
    assert_eq!((p.asset(), p.relpath()), ("a", Some("b/c")));
    let p = PluginPath::parse("go-1.23.tar/bin/go").unwrap();
    assert_eq!((p.asset(), p.relpath()), ("go-1.23.tar", Some("bin/go")));
    PluginPath::parse(&"a".repeat(64)).unwrap();
    assert!(PluginPath::parse(&"a".repeat(65)).is_err());
    assert_eq!(
        PluginPath::parse("lib/x")
            .unwrap()
            .check_kind(AssetKind::File),
        Err(PathKindError::RelpathOnFile)
    );
    assert_eq!(
        PluginPath::parse("src")
            .unwrap()
            .check_kind(AssetKind::Archive),
        Err(PathKindError::ArchiveWithoutRelpath)
    );
}
