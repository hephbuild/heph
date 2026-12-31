//! Compares what a fixed set of targets builds with a recording. This proves
//! that a change of the plugin interface changes no build output.
//!
//! `recorded_hashes/outputs.json` holds, for each target, the
//! [`output_facts`]: every artifact its consumers see and what is in it. The
//! three `recorded_hashes/runner_*.json` are outputs too, recorded by
//! [`recorded_hashes`](super::recorded_hashes).
//!
//! Every target is built from an empty cache, over each of [`SEAMS`], and
//! compared with one recording. None needs the network, a daemon or a tool
//! beyond `/bin/sh`. [`NOT_BUILT`] lists the drivers left out, and why.
//!
//! See [`RULE`] for when a value may change.
//!
//! A value is the same on every platform. No target takes the architecture of
//! this machine, and compiled-in code compresses the layers and archives at a
//! fixed level. The `exec` targets run shell builtins only, because the
//! utilities on their `PATH` are links to the running binary, here the test's.

#![expect(
    clippy::indexing_slicing,
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::driver_dep_address::{FixedTarget, Seam};
use super::recorded_hashes::{
    Case, Keys, SEAMS, bench, differences, held, input, recorded, refused,
};
use anyhow::Context as _;
use heph::engine::{OutputMatcher, ResultOptions};
use hmodel::htaddr::parse_addr;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as OutPath};
use hplugin::driver::targetdef::{InputMode, Output};
use hplugin::provider::TargetSpec;
use htestkit::output_facts;
use serde_json::{Value as Json, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

/// Rewrites the recorded file instead of comparing with it.
const UPDATE: &str = "HEPH_RECORD_OUTPUTS";

/// Written at the top of `outputs.json`.
const RULE: &str = "What targets build. A value here, and a runner_*.json beside it, changes only \
    with its driver's format version: otherwise undo what changed it. See 'A recorded key never \
    changes' in docs/CACHE_KEYS.md. //o:received is the test plugin's own and changes with what \
    that writes of a request. Adding a target adds a line and changes none. Rewrite with \
    HEPH_RECORD_OUTPUTS=1.";

/// The drivers with no target here, and why.
const NOT_BUILT: &[(&str, &str)] = &[
    ("auth.credential", "resolved by a consumer, builds nothing"),
    ("bash", "needs a bash; its run is `exec`'s"),
    ("devenv.runner", "recorded in `runner_devenv_*.json`"),
    ("go.compile", "needs a Go toolchain"),
    ("go.download", "needs a Go toolchain and the network"),
    ("go.format", "runs heph-govet, a Go binary"),
    ("go.format_check", "as `go.format`"),
    ("go.golist", "needs a Go toolchain"),
    ("go.host_toolchain", "names this machine's Go"),
    ("go.link", "needs a Go toolchain"),
    ("go.lint", "runs heph-govet"),
    ("go.lint_facts", "runs heph-govet"),
    ("go.lint_inspect", "runs heph-govet"),
    ("go.lint_std_facts", "runs heph-govet"),
    ("go.testmain", "reads what `go.golist` writes"),
    ("go.toolchain", "downloads an SDK"),
    ("go.toolchain_probe", "needs a Go toolchain"),
    ("hostbin", "names a binary of this machine"),
    ("http_fetch", "needs a server"),
    ("nix", "needs nix"),
    ("oci.builder_platform", "needs docker"),
    ("oci.docker_build", "needs docker"),
    ("oci.exists", "needs a registry"),
    ("oci.load", "needs docker"),
    ("oci.pull", "needs a registry"),
    ("oci.push", "needs a registry"),
    ("oci.runner", "recorded in `runner_oci.json`"),
    ("oci.tag", "needs a registry"),
    ("plugin", "the bench loads no plugin from a manifest"),
    ("scratch", "declares a directory, builds nothing"),
];

const SCRIPT: &str = "#!/bin/sh\necho run\n";

/// The fixture's target `name`, which collects `outputs` by group.
fn fixture(
    name: &str,
    outputs: &[(&str, Vec<Content>)],
    support: Vec<Content>,
    run: Json,
) -> anyhow::Result<Case> {
    let mut case = Case::fixture(name, vec![], "")?;
    let path = |content: &Content| OutPath {
        content: content.clone(),
        codegen_tree: CodegenMode::None,
        collect: true,
    };
    let def = case.fixture.as_mut().context("the fixture's def")?;
    def.outputs = outputs
        .iter()
        .map(|(group, paths)| Output {
            group: (*group).to_owned(),
            paths: paths.iter().map(path).collect(),
        })
        .collect();
    def.support_files = support.iter().map(path).collect();
    def.cache.enabled = true;
    case.run = run;
    named(case, name)
}

/// `case`, at `//o:<name>`.
fn named(mut case: Case, name: &str) -> anyhow::Result<Case> {
    let addr = parse_addr(&format!("//o:{name}"))?;
    if let Some(def) = &mut case.fixture {
        def.addr = addr.clone();
    }
    case.get.target_spec.addr = addr;
    Ok(case)
}

fn target(name: &str, driver: &str, config: &Json) -> anyhow::Result<Case> {
    named(
        Case::new(format!("{driver}: {name}"), driver, config)?,
        name,
    )
}

/// What the fixture's runs answer: files of every shape collected from the
/// sandbox, artifacts of the plugin's own making, and the request it was given.
fn fixtures(byte: &str, mode: u32) -> anyhow::Result<Vec<Case>> {
    let file = |p: &str| Content::FilePath(format!("o/{p}"));
    let write =
        |p: &str, text: &str| json!({"write_file": {"path": format!("o/{p}"), "text": text}});
    let files = fixture(
        "files",
        &[
            ("", vec![file("a.txt")]),
            ("bin", vec![file("run"), file("not_run")]),
            ("dir", vec![Content::DirPath("o/dir".to_owned())]),
            ("glob", vec![Content::Glob("o/g/*.txt".to_owned())]),
            ("nothing", vec![]),
        ],
        vec![file("support.txt")],
        json!([
            write("a.txt", "a"),
            write("run", SCRIPT),
            {"set_mode": {"path": "o/run", "mode": mode}},
            write("not_run", SCRIPT),
            {"set_mode": {"path": "o/not_run", "mode": 0o600}},
            write("dir/bytes", "hex:00ff0a0d80"),
            write("dir/empty", ""),
            write("dir/deep/er/é ü.txt", "x"),
            {"make_dir": "o/dir/hollow"},
            {"make_link": {"path": "o/dir/link", "target": "bytes"}},
            {"make_link": {"path": "o/dir/link_to_dir", "target": "deep/er"}},
            write("g/1.txt", "1"),
            write("g/2.txt", "2"),
            write("g/3.bin", "3"),
            write("support.txt", "s"),
        ]),
    )?;
    let made = |group: &str, name: &str, kind: &str, content: Json| {
        json!({
            "group": group, "name": name, "type": kind, "content": content,
            "hashout": format!("made-{name}"),
        })
    };
    let raw =
        |path: &str, data: &str, x: bool| json!({"Raw": {"path": path, "data": data, "x": x}});
    let own = fixture(
        "own_artifacts",
        &[("", vec![]), ("b", vec![])],
        vec![],
        json!([{"reply": {"artifacts": [
            made("", "raw", "Output", raw("o/raw", byte, false)),
            made("", "raw_x", "Output", raw("o/raw_x", SCRIPT, true)),
            made("b", "empty", "Output", raw("o/empty", "", false)),
            made("b", "file", "Output", json!({"File": {
                "source_path": "<dir>/made.bin", "out_path": "o/file", "x": true,
                "passthrough": false,
            }})),
            made("b", "tar", "Output", json!({"TarPath": {
                "path": "<dir>/made.tar", "owned": false,
            }})),
            made("", "support", "SupportFile", raw("o/support", "s", false)),
        ], "host_paths": []}}]),
    )?;
    let nothing = fixture("nothing", &[], vec![], json!([]))?;

    let mut received = Case::fixture(
        "received",
        vec![
            input("//o:files", InputMode::Standard, "whole", &[])?,
            input("//o:text_x", InputMode::Tool, "tool", &[])?,
            input("//o:files|dir", InputMode::Link, "link", &[])?,
            input(
                "//o:own_artifacts",
                InputMode::Standard,
                "own",
                &[("mine", "x")],
            )?,
            input("//o:files|glob[**/1.txt]", InputMode::Standard, "one", &[])?,
            input(
                "//o:text",
                InputMode::Standard,
                "under",
                &[("unpack_root", "tools"), ("read_only", "true")],
            )?,
        ],
        "${read://o:text} ${src://o:text} ${runtime_read://o:text}",
    )?;
    let def = received.fixture.as_mut().context("the fixture's def")?;
    def.outputs = vec![Output {
        group: String::new(),
        paths: vec![OutPath {
            content: file("request.json"),
            codegen_tree: CodegenMode::None,
            collect: true,
        }],
    }];
    received.run = json!([{"write_request": {"path": "o/request.json", "fields": [
        "target", "inputs", "scratch", "credentials", "deferred", "base_env", "args", "stdio",
        "endpoints",
    ]}}]);
    Ok(vec![files, own, nothing, named(received, "received")?])
}

/// The drivers that run in heph itself, over what [`fixtures`] built.
fn builtins() -> anyhow::Result<Vec<Case>> {
    let shell = r#"
        IFS= read -r a < "$SRC_A"
        printf '%s|%s|%s\n' "$a" "$K" "$*" > one
        if [ -x "$SRC_X" ]; then printf 'exec bit\n' > two/x; fi
        : > two/empty
        umask 077; printf 'private\n' > two/private
    "#;
    let everything = json!(["//o:files", "//o:files|bin", "//o:files|dir", "//o:text"]);
    let mut cases = vec![
        target(
            "text",
            "textfile",
            &json!({"text": "héllo\n", "out": "d/t.txt"}),
        )?,
        target(
            "text_x",
            "textfile",
            &json!({"text": SCRIPT, "out": "t.sh", "executable": true}),
        )?,
        target(
            "template",
            "template",
            &json!({
                "src": "//o:template_src", "out": "t",
                "vars": {"A": "${read://o:text}", "B": "b"},
            }),
        )?,
        target(
            "template_src",
            "textfile",
            &json!({"text": "{{A}}-{{B}}\n", "out": "t.in"}),
        )?,
        target(
            "group",
            "group",
            &json!({"deps": {"x": ["//o:files|bin"], "y": ["//o:text"]}}),
        )?,
        target("group_all", "group", &json!({"deps": everything}))?,
        target(
            "relocate",
            "relocate",
            &json!({"dep": "//o:files|dir", "strip_prefix": "o/dir", "prefix": "moved"}),
        )?,
        target("fs_file", "fs", &json!({"f": "f/x.sh"}))?,
        target("fs_glob", "fs", &json!({"p": "f/**/*", "e": "f/skip.txt"}))?,
        target(
            "shell",
            "exec",
            &json!({
                "run": ["/bin/sh", "-c", shell, "sh", "${read://o:text}", "arg"],
                "deps": {"a": ["//o:text"], "x": ["//o:files|bin[**/run]"]},
                "env": {"K": "v"},
                "out": {"one": ["one"], "two": ["two/"]},
            }),
        )?,
    ];
    for format in ["tar", "tar.gz", "tar.zst", "zip"] {
        let name = format.replace('.', "_");
        cases.push(target(
            &format!("create_{name}"),
            "archive.create",
            &json!({"deps": ["//o:files|bin", "//o:files|dir"], "out": format!("a.{format}")}),
        )?);
        cases.push(target(
            &format!("extract_{name}"),
            "archive.extract",
            &json!({"src": format!("//o:create_{name}"), "out": "tree", "format": format}),
        )?);
    }
    Ok(cases)
}

/// The targets the buildfile provider makes for the package `b`, whose BUILD
/// file is badly formatted, and the checks of `w`, whose file is not.
fn buildfile() -> impl Iterator<Item = anyhow::Result<Case>> {
    [
        ("buildfile.format", "//b:build-format"),
        ("buildfile.format_check", "//w:build-format-check"),
        ("buildfile.lint_check", "//w:build-lint-check"),
    ]
    .into_iter()
    .map(|(driver, addr)| {
        let mut case = Case::new(addr, driver, &json!({}))?;
        case.get.target_spec.addr = parse_addr(addr)?;
        Ok(case)
    })
}

/// The drivers that ship in a cdylib.
fn plugins() -> anyhow::Result<Vec<Case>> {
    let api = "https://api.github.com";
    let release = json!({"assets": [
        {"name": "a", "url": format!("{api}/repos/o/r/releases/assets/1")},
        {"name": "b", "url": format!("{api}/repos/o/r/releases/assets/2")},
    ]});
    let report = json!({
        "heph:meta": {
            "report": 2, "variant": "plain", "run_tests": true,
            "max_issues_per_linter": 0, "max_same_issues": 0,
        },
        "example.com/a": {"mylint": [{
            "linter": "mylint", "posn": "l/a.go:3:5", "file": "l/a.go", "line": 3,
            "message": "m", "fix_only": true,
            "suggested_fixes": [{"edits": [
                {"filename": "l/a.go", "start": 15, "end": 16, "new": "fixed"},
            ]}],
        }]},
    });
    let platforms = json!(["linux/amd64", "linux/arm64"]);
    let mut cases = vec![
        target(
            "release",
            "textfile",
            &json!({"text": release.to_string(), "out": "r.json"}),
        )?,
        target(
            "asset_url",
            "gh.asset_url",
            &json!({"src": "//o:release", "asset": "b", "api": api}),
        )?,
        target(
            "report",
            "textfile",
            &json!({"text": report.to_string(), "out": "lint-report.json"}),
        )?,
        target(
            "lint_gate",
            "go.lint_gate",
            &json!({"deps": {"report": ["//o:report"], "": ["//l:src"]}, "report_builds": ["v=a"]}),
        )?,
        target(
            "layer",
            "oci.layer",
            &json!({"srcs": ["//o:files|bin", "//o:files|dir"], "prefix": "/usr"}),
        )?,
        target(
            "layer_plain",
            "oci.layer",
            &json!({"srcs": ["//o:text"], "prefix": "/etc", "compress": false, "mode": "0640"}),
        )?,
        target("layer_tar", "oci.layer", &json!({"tar": "//o:create_tar"}))?,
        target(
            "image_base",
            "oci.image",
            &json!({
                "layers": ["//o:layer"], "platforms": platforms, "layout": true,
                "env": {"A": "a"}, "cmd": ["c"],
            }),
        )?,
        target(
            "image",
            "oci.image",
            &json!({
                "base": "//o:image_base", "layers": ["//o:layer_plain"],
                "layers_by_platform": {
                    "linux/amd64": ["//o:layer_plain"], "linux/arm64": ["//o:layer_tar"],
                },
                "platforms": platforms, "env": {"B": "b"}, "entrypoint": ["/usr/o/run"],
                "labels": {"l": "1"}, "exposed_ports": ["80/tcp"], "user": "1", "workdir": "/w",
            }),
        )?,
    ];
    for arch in ["amd64", "arm64"] {
        let config = json!({"layers": ["//o:layer"], "platforms": [format!("linux/{arch}")]});
        cases.push(target(&format!("image_{arch}"), "oci.image", &config)?);
        cases.push(target(
            &format!("image_docker_{arch}"),
            "oci.image",
            &json!({
                "layers": ["//o:layer_plain"], "platforms": [format!("linux/{arch}")],
                "format": "docker",
            }),
        )?);
    }
    let images = json!({"images": ["//o:image_amd64", "//o:image_arm64"]});
    cases.push(target("index", "oci.index", &images)?);

    // The fixer rewrites the sources of its own package.
    let mut source = target(
        "src",
        "textfile",
        &json!({"text": "package a\nvar x = 1\n", "out": "a.go"}),
    )?;
    source.get.target_spec.addr = parse_addr("//l:src")?;
    let mut fix = target(
        "lint_fix",
        "go.lint_fix",
        &json!({
            "deps": {"report": ["//o:report"], "": ["//l:src"]}, "report_builds": ["v=a"],
            "out": {"": ["a.go"]},
        }),
    )?;
    fix.get.target_spec.addr = parse_addr("//l:lint_fix")?;
    cases.extend([source, fix]);
    Ok(cases)
}

/// Every target, with `byte` in an artifact the fixture hands over and `mode`
/// on a file it writes.
fn cases(byte: &str, mode: u32) -> anyhow::Result<Vec<Case>> {
    let mut cases = fixtures(byte, mode)?;
    cases.extend(builtins()?);
    for case in buildfile() {
        cases.push(case?);
    }
    cases.extend(plugins()?);
    // Without the driver in the name, only the fixture's results say which
    // driver made them.
    for case in &mut cases {
        let FixedTarget { target_spec, .. } = &mut case.get;
        let TargetSpec { driver, addr, .. } = target_spec;
        case.name = format!("{driver} {}", addr.format());
    }
    Ok(cases)
}

/// What the runs of the fixture and `fs` read.
fn write_files(script_dir: &Path, workspace: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(script_dir.join("made.bin"), [0, 1, 254, 255])?;
    let mut tar = tar::Builder::new(std::fs::File::create(script_dir.join("made.tar"))?);
    let mut header = tar::Header::new_ustar();
    header.set_size(3);
    header.set_mode(0o755);
    tar.append_data(&mut header, "o/in_tar", &b"tar"[..])?;
    let mut header = tar::Header::new_ustar();
    header.set_size(0);
    header.set_mode(0o777);
    header.set_entry_type(tar::EntryType::Symlink);
    tar.append_link(&mut header, "o/link_in_tar", "in_tar")?;
    tar.finish()?;
    for (file, text) in [
        ("b/BUILD", "x   =  [1,\n2]\n"),
        ("f/x.sh", SCRIPT),
        ("f/skip.txt", "skipped"),
        ("f/sub/y.txt", "y"),
    ] {
        let path = workspace.join(file);
        std::fs::create_dir_all(path.parent().context("a package")?)?;
        std::fs::write(path, text)?;
    }
    std::fs::set_permissions(
        workspace.join("f/x.sh"),
        std::fs::Permissions::from_mode(0o755),
    )?;
    Ok(())
}

/// Builds `cases`; every one that fails is an error.
async fn build(seam: Seam, cases: &[Case]) -> anyhow::Result<Keys> {
    let dir = hcore::fsutil::tempdir().context("tempdir")?;
    let bench = bench(seam, cases, dir.path())?;
    write_files(dir.path(), bench.dir.path()).context("the files the targets read")?;
    let mut built = Keys::new();
    let mut failed = Vec::new();
    for case in cases {
        let addr = &case.get.target_spec.addr;
        let ran = Arc::clone(&bench.engine)
            .result_addr(
                bench.engine.new_state(),
                addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await;
        let found = ran.and_then(|ran| output_facts(&bench.engine, addr, &ran));
        match found {
            Ok(facts) => {
                built.insert(case.name.clone(), facts);
            }
            Err(e) if refused(&case.name, &e) => {}
            Err(e) => failed.push(format!("{}: {e:#}", case.name)),
        }
    }
    anyhow::ensure!(failed.is_empty(), "not built:\n{}", failed.join("\n"));
    Ok(built)
}

fn recording() -> anyhow::Result<Keys> {
    let text = std::fs::read(recorded("outputs.json"))
        .with_context(|| format!("run with {UPDATE}=1 to record it"))?;
    let mut was: Json = serde_json::from_slice(&text).context("reading the recording")?;
    serde_json::from_value(was["targets"].take()).context("its targets")
}

/// The byte and the mode the recording has, which
/// [`one_byte_or_one_mode_over_the_interface_differs`] changes.
const BYTE: &str = "hex:00ff7f";
const MODE: u32 = 0o755;

#[tokio::test]
async fn outputs_are_as_recorded() -> anyhow::Result<()> {
    let cases = cases(BYTE, MODE)?;
    let mut wrong = Vec::new();
    for (seam, wrap) in SEAMS {
        let now = build(wrap, &cases).await.context(seam)?;
        if seam == "linked" && std::env::var_os(UPDATE).is_some() {
            let mut text = serde_json::to_string_pretty(&json!({"rule": RULE, "targets": now}))?;
            text.push('\n');
            std::fs::write(recorded("outputs.json"), text).context("writing the recording")?;
        }
        let lines = differences(&held(seam, recording()?), &now);
        wrong.extend(lines.iter().map(|line| format!("{seam}: {line}")));
    }
    assert!(
        wrong.is_empty(),
        "{} does not hold. {RULE}\n{}",
        recorded("outputs.json").display(),
        wrong.join("\n")
    );
    Ok(())
}

/// The comparison can fail. A change to one byte of an artifact the plugin hands
/// over, or to the mode of one file its run wrote, changes that target's value
/// and no other.
#[tokio::test]
async fn one_byte_or_one_mode_over_the_interface_differs() -> anyhow::Result<()> {
    let recorded = recording()?;
    let own = "reflector.keyed //o:own_artifacts";
    let files = "reflector.keyed //o:files";
    for (seam, wrap) in SEAMS {
        for (byte, mode, changed, same) in
            [("hex:00ff7e", MODE, own, files), (BYTE, 0o644, files, own)]
        {
            let wanted = [own, files];
            let mut cases = cases(byte, mode)?;
            cases.retain(|c| wanted.contains(&c.name.as_str()));
            let now = build(wrap, &cases).await.context(seam)?;
            let was = |name: &str| recorded.get(name).context("a recorded target");
            assert_ne!(was(changed)?, &now[changed], "{seam}: {changed}");
            assert_eq!(was(same)?, &now[same], "{seam}: {same}");
        }
    }
    Ok(())
}

/// A def that names its outputs and support files in another order builds the
/// same, over the plugin interface and linked in. The key sorts them, so a
/// driver may leave the order out of its def hash. One key must then have one
/// hashout.
#[tokio::test]
async fn the_order_of_a_defs_paths_changes_no_output() -> anyhow::Result<()> {
    let names = ["o/a", "o/c", "o/b"];
    let made = |names: &[&str]| -> anyhow::Result<Vec<Case>> {
        let paths: Vec<Content> = names
            .iter()
            .map(|p| Content::FilePath((*p).to_owned()))
            .collect();
        let steps = ["o/a", "o/b", "o/c"].map(|p| json!({"write_file": {"path": p, "text": p}}));
        let mut case = fixture("ordered", &[("", paths.clone())], paths, json!(steps))?;
        case.name = "ordered".to_owned();
        Ok(vec![case])
    };
    let mut other_way = names;
    other_way.reverse();
    for (seam, wrap) in SEAMS {
        let first = build(wrap, &made(&names)?).await.context(seam)?;
        let second = build(wrap, &made(&other_way)?).await.context(seam)?;
        assert_eq!(first, second, "{seam}");
    }
    Ok(())
}

/// Every driver the plugins register is built here, or listed with a reason.
#[tokio::test]
async fn every_registered_driver_is_built_or_listed() -> anyhow::Result<()> {
    let cases = cases(BYTE, MODE)?;
    let dir = hcore::fsutil::tempdir().context("tempdir")?;
    let engine = bench(SEAMS[0].1, &cases, dir.path())?.engine;
    let mut covered: BTreeSet<&str> = cases
        .iter()
        .map(|c| c.get.target_spec.driver.as_str())
        .collect();
    for (driver, _) in NOT_BUILT {
        assert!(
            covered.insert(driver),
            "{driver} is built: drop it from NOT_BUILT"
        );
    }
    let registered = engine.driver_names();
    let registered: BTreeSet<&str> = registered.iter().map(|d| d.as_ref()).collect();
    assert_eq!(
        covered, registered,
        "the drivers accounted for, and all of them"
    );
    Ok(())
}
