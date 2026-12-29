//! `plugins/jq`, the published example of a Starlark plugin: the checked-in
//! manifest and functions, over the engine `heph` builds.
//!
//! No test but the `#[ignore]`d one downloads jq: the others put [`JQ`] in its
//! place, which prints what it was called with.

use std::path::{Path, PathBuf};

use heph::commands::tool::plugin::check;
use heph::engine::PluginLoad;
use heph::engine::plugin_manifest::Platform;
use heph::engine::plugin_pack::{self, DirEncoding, PackOptions};
use serde_json::{Value, json};

use crate::plugin_cli::{Ws, run};

/// Prints its options and the filter, each in brackets, then the files' lines.
/// Shell builtins only: a target's `cat` is the running heph, here this test.
const JQ: &str = r#"#!/bin/sh
printf '[%s]' "$1" "$2" "$3"
echo
shift 3
for f; do
    while read -r line; do echo "$line"; done < "$f"
done
"#;

/// The plugin as it is checked in.
fn plugin_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/jq")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).expect("read")
}

fn json_at(path: &Path) -> Value {
    serde_json::from_str(&read(path)).expect("json")
}

/// A workspace of `files` that loads the plugin, with `jq` as its `jq` asset
/// where given.
fn ws(jq: Option<&str>, files: &[(&str, &str)]) -> Ws {
    let ws = Ws::new(files);
    ws.write(
        ".hephconfig",
        "plugins:\n  - builtin: buildfile\n  - builtin: bash\n  - path: jq/plugin.json\n\
         telemetry:\n  enabled: false\n",
    );
    let mut manifest = json_at(&plugin_dir().join("plugin.json"));
    if let Some(script) = jq {
        use std::os::unix::fs::PermissionsExt as _;
        ws.write("jq/jq", script);
        std::fs::set_permissions(
            ws.root.join("jq/jq"),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
        let asset = manifest.pointer_mut("/assets/jq").expect("asset jq");
        *asset = json!([{"local": "jq"}]);
    }
    ws.write("jq/plugin.json", &manifest.to_string());
    ws.write(
        "jq/src/functions.star",
        &read(&plugin_dir().join("src/functions.star")),
    );
    ws
}

/// `src` is a file's name in the calling package, which is `file()` of it, or
/// any address: `file()`'s, `glob()`'s, and a target's in each of its forms.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn src_is_a_file_name_or_an_address() {
    let ws = ws(
        Some(JQ),
        &[
            ("a/x.json", "x\n"),
            ("a/sub/y.json", "y\n"),
            (
                "a/BUILD",
                r#"
target(name = "made", driver = "bash", run = "echo made > $OUT", out = "made.json")
def value(name, src):
    heph.jq.jq_value(name = name, src = src, spec = ".")
value("name", "x.json")
value("dot", "./x.json")
value("nested", "sub/y.json")
value("file", file("x.json"))
value("glob", glob("**/*.json"))
value("short", ":made")
value("full", "//a:made")
value("relative", "../a:made")
"#,
            ),
        ],
    );
    let e = ws.engine();
    for (target, want) in [
        ("name", "x\n"),
        ("dot", "x\n"),
        ("nested", "y\n"),
        ("file", "x\n"),
        // Several files, in the order of their paths.
        ("glob", "y\nx\n"),
        ("short", "made\n"),
        ("full", "made\n"),
        ("relative", "made\n"),
    ] {
        let got = run(&e, &format!("//a:{target}")).await.expect(target);
        assert_eq!(got, format!("[--raw-output][--][.]\n{want}"), "{target}");
    }
}

/// jq gets the filter as it is written: the shell sees no quote and no
/// variable in it, and one that starts with a dash is not an option.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_filter_is_not_shell_text() {
    let filters = [
        r#".["it's"] + "\"q\"" + "$HOME" + `id` + $(id)"#,
        "-1 | . * 2",
        ".a |\n.b",
    ];
    let build: String = filters
        .iter()
        .enumerate()
        .map(|(i, f)| {
            // A JSON string is a Starlark one.
            let f = json!(f);
            format!("heph.jq.jq_value(name = \"f{i}\", src = \"x.json\", spec = {f})\n")
        })
        .collect();
    let ws = ws(Some(JQ), &[("a/x.json", "x\n"), ("a/BUILD", &build)]);
    let e = ws.engine();
    for (i, filter) in filters.iter().enumerate() {
        let got = run(&e, &format!("//a:f{i}")).await.expect(filter);
        assert_eq!(got, format!("[--raw-output][--][{filter}]\nx\n"));
    }
}

/// The README's example: another target takes the value with `${read://…}`,
/// without the newline jq ends it with.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_target_reads_the_value() {
    let ws = ws(
        Some("#!/bin/sh\necho 1.2.3\n"),
        &[
            ("app/package.json", "{\"version\": \"1.2.3\"}\n"),
            ("app/BUILD", README_BUILD),
        ],
    );
    let got = run(&ws.engine(), "//app:tag").await.expect("tag");
    assert_eq!(got, "v1.2.3\n");
    let readme = read(&plugin_dir().join("README.md"));
    assert!(
        readme.contains(README_BUILD),
        "the README has another example"
    );
}

const README_BUILD: &str = r#"heph.jq.jq_value(name = "version", src = "package.json", spec = ".version")

target(
    name = "tag",
    driver = "bash",
    env = {"VERSION": "${read://app:version}"},
    run = "echo v$VERSION > $OUT",
    out = "tag.txt",
)
"#;

/// The checked-in manifest passes `check`, and `pack` publishes it for every
/// platform heph supports, with jq's own urls and checksums.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_checked_in_plugin_checks_and_packs() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let load = PluginLoad::new(&dir.path().join("store"), Platform::host());
    let plugin = plugin_dir();
    let checked = check::check(plugin.to_str().expect("utf-8"), &load, None)
        .await
        .expect("the manifest checks");
    assert!(checked.failure.is_none(), "{:?}", checked.failure);

    let packed = plugin_pack::pack(
        &plugin.join("plugin.json"),
        &PackOptions {
            out: dir.path().join("out"),
            dir_encoding: DirEncoding::TarZstd,
            version: None,
            base_url: None,
        },
    )
    .expect("packs");
    assert_eq!(packed.warnings, Vec::<String>::new());
    let published = json_at(&packed.manifest);
    assert_eq!(
        published["assets"]["src"][0]["url"],
        "plugin-jq-src.tar.zst"
    );
    let jq = &published["assets"]["jq"];
    assert_eq!(
        jq,
        &json_at(&plugin.join("plugin.json"))["assets"]["jq"],
        "as written"
    );
    let platforms: Vec<String> = jq
        .as_array()
        .expect("variants")
        .iter()
        .map(|v| {
            format!(
                "{}/{}",
                v["os"].as_str().expect("os"),
                v["arch"].as_str().expect("arch")
            )
        })
        .collect();
    assert_eq!(platforms, ["darwin/arm64", "linux/amd64", "linux/arm64"]);
}

/// With the real jq, downloaded from its release: a string without its quotes,
/// `null` for a field that is not there, and a filter over several files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "downloads jq from GitHub"]
async fn with_the_real_jq() {
    let ws = ws(
        None,
        &[
            ("app/package.json", "{\"version\": \"1.2.3\"}\n"),
            ("app/BUILD", README_BUILD),
            ("a/x.json", "{\"it's\": \"X\"}\n"),
            ("a/y.json", "{}\n"),
            (
                "a/BUILD",
                r#"heph.jq.jq_value(name = "v", src = glob("*.json"), spec = ".[\"it's\"]")"#,
            ),
        ],
    );
    let e = ws.engine();
    assert_eq!(run(&e, "//app:tag").await.expect("tag"), "v1.2.3\n");
    assert_eq!(run(&e, "//a:v").await.expect("v"), "X\nnull\n");
}
