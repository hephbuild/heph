use super::*;
use hcore::hartifactcontent::{Content, WalkEntry, WalkEntryKind};
use hcore::hasync::StdCancellationToken;
use hcore::htvalue::Value;
use hmodel::htaddr::parse_addr;
use hplugin::driver::Driver as _;
use hplugin::driver::RunInput;
use hplugin::driver::targetdef::wants_source_map;
use hplugin::provider::TargetSpec;
use inputartifact::Type::{Dep, Support};
use std::sync::atomic::{AtomicUsize, Ordering};

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

fn list(items: &[&str]) -> Value {
    Value::List(items.iter().map(|v| s(v)).collect())
}

fn dict(entries: &[(&str, &str)]) -> Value {
    Value::Map(
        entries
            .iter()
            .map(|(k, v)| ((*k).to_string(), s(v)))
            .collect(),
    )
}

async fn parse_at(addr: &str, config: &[(&str, Value)]) -> anyhow::Result<TargetDef> {
    let req = ParseRequest {
        request_id: "test".to_string(),
        target_spec: Arc::new(TargetSpec {
            addr: parse_addr(addr).expect("addr"),
            driver: DRIVER_NAME.to_string(),
            config: config
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect(),
            ..Default::default()
        }),
    };
    Ok(Driver
        .parse(req, &StdCancellationToken::new())
        .await?
        .target_def)
}

/// `//pkg:r` over `//a:t` with `options`.
async fn try_parse(options: &[(&str, Value)]) -> anyhow::Result<TargetDef> {
    let mut config = vec![("dep", s("//a:t"))];
    config.extend(options.iter().cloned());
    parse_at("//pkg:r", &config).await
}

/// A dep's artifact that counts how often it is listed, and how often it is
/// listed or hashed outside a blocking job, and refuses to be read.
struct Artifact {
    paths: Vec<String>,
    hashout: &'static str,
    listed: AtomicUsize,
    on_a_worker: AtomicUsize,
}

impl Artifact {
    fn new(paths: &[&str]) -> Arc<Self> {
        Self::hashed("dephash", paths)
    }

    fn hashed(hashout: &'static str, paths: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            paths: paths.iter().map(|p| (*p).to_string()).collect(),
            hashout,
            listed: AtomicUsize::new(0),
            on_a_worker: AtomicUsize::new(0),
        })
    }

    fn note_thread(&self) {
        if !hcore::blocking::in_blocking_job() {
            self.on_a_worker.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Content for Artifact {
    fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
        anyhow::bail!("a relocate reads no byte")
    }
    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        Ok(Box::new(self.paths.iter().map(|p| {
            Ok(WalkEntry {
                path: PathBuf::from(p),
                kind: WalkEntryKind::File {
                    data: Box::new(std::io::empty()),
                    x: false,
                    size: 0,
                },
            })
        })))
    }
    fn hashout(&self) -> anyhow::Result<String> {
        self.note_thread();
        Ok(self.hashout.to_string())
    }
    fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
        self.note_thread();
        self.listed.fetch_add(1, Ordering::Relaxed);
        Ok(self.paths.iter().map(PathBuf::from).collect())
    }
}

fn input(addr: &str, r#type: inputartifact::Type, content: &Arc<Artifact>) -> RunInput {
    RunInput {
        artifact: inputartifact::InputArtifact {
            r#type,
            origin_id: "relocate:dep".to_owned(),
            content: Arc::clone(content) as Arc<dyn Content>,
        },
        hash: Default::default(),
        origin_id: "relocate:dep".to_owned(),
        source_addr: parse_addr(addr).expect("addr"),
        filters: vec![],
        annotations: Default::default(),
    }
}

async fn run(def: &TargetDef, inputs: Vec<RunInput>) -> anyhow::Result<RunResponse> {
    let request_id = "test".to_string();
    let mut req = RunRequest::new(&request_id, def, PathBuf::new());
    req.inputs = inputs;
    req.hashin = Some("hashin");
    Driver.run(req, &StdCancellationToken::new()).await
}

/// The paths a run gives, sorted.
fn paths(resp: &RunResponse) -> Vec<String> {
    let mut paths: Vec<String> = resp
        .artifacts
        .iter()
        .flat_map(|a| a.entry_paths().expect("paths"))
        .map(|p| p.to_str().expect("utf-8").to_owned())
        .collect();
    paths.sort();
    paths
}

/// What `options` give over one dep that emits `files`, or the error.
async fn relocate(options: &[(&str, Value)], files: &[&str]) -> Result<Vec<String>, String> {
    let def = try_parse(options).await.map_err(|e| format!("{e:#}"))?;
    let resp = run(&def, vec![input("//a:t", Dep, &Artifact::new(files))])
        .await
        .map_err(|e| format!("{e:#}"))?;
    Ok(paths(&resp))
}

/// The error of stripping `out` off several inputs, if any.
async fn strip_out(deps: &[(&str, inputartifact::Type, &str)]) -> Option<String> {
    let def = try_parse(&[("strip_prefix", s("out"))])
        .await
        .expect("parse");
    let inputs = deps
        .iter()
        .map(|(addr, r#type, path)| input(addr, *r#type, &Artifact::new(&[path])))
        .collect();
    run(&def, inputs).await.err().map(|e| format!("{e:#}"))
}

#[tokio::test]
async fn options_place_files() {
    let yq = &["a/out/bin/yq", "a/out/README.md"][..];
    for (options, files, want) in [
        (vec![("include", list(&["**"]))], yq, vec![yq[1], yq[0]]),
        (vec![("include", list(&["**/yq*"]))], yq, vec![yq[0]]),
        // A defensive `**` pattern is normal.
        (
            vec![("exclude", list(&["**/*.md", "**/*.txt"]))],
            yq,
            vec![yq[0]],
        ),
        // It matches a file, though one that `include` left out before it.
        (
            vec![
                ("include", list(&["**/yq"])),
                ("exclude", list(&["a/out/*.md"])),
            ],
            yq,
            vec![yq[0]],
        ),
        (
            vec![("strip_prefix", s("./a//out/")), ("prefix", s("x"))],
            yq,
            vec!["x/README.md", "x/bin/yq"],
        ),
        (
            vec![("exclude", list(&["**/*.md"])), ("rename", s("bin/yq"))],
            yq,
            vec!["bin/yq"],
        ),
        (
            vec![
                ("rename", dict(&[("a/out/README.md", "doc")])),
                ("strip_prefix", s("a/out")),
            ],
            yq,
            vec!["bin/yq", "doc"],
        ),
        (vec![("prefix", s("é"))], &["ü"], vec!["é/ü"]),
        // A name is bytes: a backslash is no separator.
        (vec![("prefix", s("x"))], &["a\\b"], vec!["x/a\\b"]),
    ] {
        assert_eq!(
            relocate(&options, files).await.expect("placed"),
            want,
            "{options:?}"
        );
    }
}

/// Each row of the "applies to nothing" table.
#[tokio::test]
async fn an_option_that_applies_to_nothing_is_refused() {
    let two = &["a/out/x", "a/output/y"][..];
    for (options, files, want) in [
        (vec![], two, "no option is set"),
        (vec![("rename", dict(&[]))], two, "no option is set"),
        (
            vec![("include", list(&["**/x", "out/*"]))],
            two,
            "`include` \"out/*\" matches no file. It is matched against each path as the dep \
             emits it, from the workspace root: a/out/x, a/output/y",
        ),
        (
            vec![("exclude", list(&["**"]))],
            two,
            "`exclude` leaves no file of: a/out/x, a/output/y",
        ),
        // Written from the dep's package, as a `group` once took it.
        (
            vec![("exclude", list(&["**/z", "out/*"]))],
            two,
            "`exclude` \"out/*\" matches no file. It is matched against each path as the dep \
             emits it, from the workspace root: a/out/x, a/output/y",
        ),
        // One of them is under it; `a/output` is not `a/out`.
        (
            vec![("strip_prefix", s("a/out"))],
            two,
            "not under `strip_prefix` \"a/out\": a/output/y.",
        ),
        (
            vec![("strip_prefix", s("a/out/x"))],
            &two[..1],
            "not under `strip_prefix`",
        ),
        (
            vec![("rename", s("x"))],
            two,
            "places one file, and 2 are left: a/out/x, a/output/y",
        ),
        (
            vec![("rename", dict(&[("out/x", "x")]))],
            two,
            "`rename` key \"out/x\" is not a path the dep emits; it emits: a/out/x, a/output/y",
        ),
        (
            vec![
                ("rename", dict(&[("a/out/x", "x")])),
                ("include", list(&["**/y"])),
            ],
            two,
            "`rename` key \"a/out/x\" is left out by `include`/`exclude`",
        ),
        (
            vec![("rename", dict(&[("a/out/x", "x")])), ("prefix", s("lib"))],
            &two[..1],
            "`prefix` applies to no file",
        ),
        (
            vec![("rename", s("x")), ("prefix", s("lib"))],
            &two[..1],
            "cannot be set with it",
        ),
        (vec![("prefix", s("x"))], &[], "no output file"),
    ] {
        let err = relocate(&options, files).await.expect_err("refused");
        assert!(err.contains("relocate //pkg:r"), "{options:?}: {err}");
        assert!(err.contains(want), "{options:?}: {err}");
    }
}

/// R5, at parse, for every option that holds a path.
#[tokio::test]
async fn a_path_outside_the_sandbox_is_refused_at_parse() {
    for (value, why) in [
        ("/", "absolute"),
        ("/x", "absolute"),
        ("..", "`..`"),
        ("../x", "`..`"),
        ("a/../x", "`..`"),
        ("", "empty"),
        (".", "empty"),
        ("./", "empty"),
        ("a\0b", "NUL"),
    ] {
        for (option, config) in [
            ("strip_prefix", s(value)),
            ("prefix", s(value)),
            ("rename", s(value)),
            ("rename", dict(&[("a/x", value)])),
        ] {
            let err = try_parse(&[(option, config)]).await.err().expect(value);
            let msg = format!("{err:#}");
            for part in [option, &format!("{value:?}"), why] {
                assert!(msg.contains(part), "{option} {value:?}: {part} in {msg}");
            }
        }
    }
}

/// Only the function replaces `{package}`. In a pattern it would be a choice of
/// one name, `package`. The function's own patterns escape it.
#[tokio::test]
async fn a_literal_package_placeholder_is_refused_at_parse() {
    for (option, value) in [
        ("include", list(&["**/x", "{package}/*"])),
        ("exclude", list(&["{{package},x}/*"])),
        ("strip_prefix", s("{package}/out")),
        ("prefix", s("etc/{package}")),
        ("rename", s("bin/{package}")),
        ("rename", dict(&[("{package}/x", "x")])),
        ("rename", dict(&[("a/x", "{package}/x")])),
    ] {
        let err = try_parse(&[(option, value.clone())])
            .await
            .err()
            .expect("refused");
        let msg = format!("{err:#}");
        let want = "only heph.relocate.files replaces `{package}`";
        for part in ["relocate //pkg:r", &format!("`{option}`"), want] {
            assert!(msg.contains(part), "{option} {value:?}: {part} in {msg}");
        }
    }
    for value in [r"\{package\}/*", "{package,x}/*"] {
        try_parse(&[("include", list(&[value]))])
            .await
            .expect(value);
    }
}

/// `dep` is one reference, and an unknown option (`cache`) is refused.
#[tokio::test]
async fn one_dep_is_required() {
    for (config, want) in [
        (vec![("prefix", s("x"))], "missing required `dep`"),
        (vec![("prefix", s("x")), ("dep", list(&["//a:t"]))], "dep"),
        (
            vec![
                ("prefix", s("x")),
                ("dep", s(":t")),
                ("cache", Value::Bool(true)),
            ],
            "cache",
        ),
        (
            vec![("prefix", s("x")), ("dep", s(":t")), ("include", s("{a"))],
            "invalid glob",
        ),
    ] {
        let err = parse_at("//pkg:r", &config).await.err().expect(want);
        assert!(format!("{err:#}").contains(want), "{want}: {err:#}");
    }
}

#[tokio::test]
async fn the_def_is_a_real_uncached_target() {
    let def = try_parse(&[("prefix", s("./lib//x/"))])
        .await
        .expect("parse");
    assert!(!def.transparent && !def.cache.enabled);
    assert_eq!(
        def.resources.declared("cpu"),
        Some(hplugin::driver::Resources::VIEW_CPU)
    );
    let [dep] = def.inputs.as_slice() else {
        panic!("one input, not {}", def.inputs.len());
    };
    assert_eq!(dep.origin_id, "relocate:dep");
    assert_eq!(dep.dep_name, "dep");
    // No path depends on who made a file, so its address is in no key.
    assert!(!wants_source_map(&dep.annotations));

    let hash = async |addr: &str, dep: &str, option: (&'static str, Value)| {
        parse_at(addr, &[("dep", s(dep)), option])
            .await
            .expect("parse")
            .hash
    };
    let lib = || ("prefix", s("lib/x"));
    // Pinned: a change of it reruns every consumer of a relocated file, so it
    // is made on purpose, with a bump of `DEF_FORMAT`.
    assert_eq!(String::from_utf8_lossy(&def.hash), "873ebb286953e052");
    assert_eq!(hash("//pkg:r", "//a:t", lib()).await, def.hash, "spelling");
    assert_eq!(hash("//pkg:r", "//b:u", lib()).await, def.hash, "the dep");
    // Nor is the target's own name in it: no driver hashes that.
    assert_eq!(hash("//pkg:q", "//a:t", lib()).await, def.hash, "its name");
    let other = ("strip_prefix", s("lib/x"));
    assert_ne!(hash("//pkg:r", "//a:t", other).await, def.hash);

    let resources = Value::Map([("cpu".to_string(), Value::Int(2))].into());
    let declared = try_parse(&[lib(), ("resources", resources)])
        .await
        .expect("parse");
    assert_eq!(declared.resources.declared("cpu"), Some("2"));
    assert_eq!(declared.hash, def.hash, "a declaration moves no key");
}

/// One view per artifact with a file left, each listed once, and the recorded
/// hashout is the view's own. A support file keeps its path; a filter on the
/// dep narrows its outputs before the options see them.
#[tokio::test]
async fn each_artifact_is_one_view_listed_once() {
    let def = try_parse(&[("prefix", s("lib")), ("exclude", list(&["d"]))])
        .await
        .expect("parse");
    let artifacts = [
        Artifact::new(&["a", "b/c"]),
        Artifact::new(&["d"]),
        Artifact::new(&["share/s"]),
    ];
    let mut inputs = vec![
        input("//a:t", Dep, &artifacts[0]),
        input("//b:t", Dep, &artifacts[1]),
        input("//a:t", Support, &artifacts[2]),
    ];
    inputs[0].filters = vec!["b/*".to_owned()];
    let resp = run(&def, inputs).await.expect("run");
    assert_eq!(paths(&resp), ["lib/b/c", "share/s"]);
    assert_eq!(resp.artifacts.len(), 2, "nothing is left of //b:t");
    for artifact in &resp.artifacts {
        let outputartifact::Content::View(v) = &artifact.content else {
            panic!("not a view");
        };
        assert_eq!(artifact.hashout, v.view.hashout().expect("hashout"));
    }
    for artifact in &artifacts {
        assert_eq!(artifact.listed.load(Ordering::Relaxed), 1);
    }
}

/// Listing an artifact scans it in the cache, and can wait for a write to it,
/// so it must hold no runtime worker (`in_blocking_job` is the witness).
#[tokio::test]
async fn the_dep_is_listed_and_hashed_off_the_workers() {
    let def = try_parse(&[("prefix", s("lib"))]).await.expect("parse");
    let artifacts = [Artifact::new(&["a"]), Artifact::new(&["share/s"])];
    let inputs = vec![
        input("//a:t", Dep, &artifacts[0]),
        input("//a:t", Support, &artifacts[1]),
    ];
    run(&def, inputs).await.expect("run");
    for artifact in &artifacts {
        assert_eq!(artifact.listed.load(Ordering::Relaxed), 1);
        assert_eq!(artifact.on_a_worker.load(Ordering::Relaxed), 0);
    }
}

/// With no hashout of the source, the view's would be empty too, and the paths
/// would be in no consumer's key.
#[tokio::test]
async fn a_dep_without_a_hashout_is_refused() {
    let def = try_parse(&[("prefix", s("lib"))]).await.expect("parse");
    let inputs = vec![input("//a:t", Dep, &Artifact::hashed("", &["a"]))];
    let err = run(&def, inputs).await.err().expect("refused");
    let err = format!("{err:#}");
    for part in ["relocate //pkg:r", "//a:t", "no content hash"] {
        assert!(err.contains(part), "{part} is not in: {err}");
    }
}

/// Paths that differ only by case or Unicode normalization are one path on
/// macOS and two on Linux, where a relocate may make such a pair, or pass on one
/// that the dep has.
#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "a Mac refuses such names")]
async fn a_case_clash_is_two_files_on_linux() {
    let clash = [("a/x", "etc/README"), ("b/x", "etc/readme")];
    let moved = relocate(&[("rename", dict(&clash))], &["a/x", "b/x"]).await;
    assert_eq!(moved.expect("two files"), ["etc/README", "etc/readme"]);
    let moved = relocate(&[("strip_prefix", s("p"))], &["p/Lib/x", "p/lib/x"]).await;
    assert_eq!(moved.expect("two files"), ["Lib/x", "lib/x"]);
}

/// On a Mac a relocate has no such pair, of files or of directories, one the dep
/// already has included.
#[tokio::test]
#[cfg_attr(target_os = "linux", ignore = "Linux takes such names")]
async fn a_case_clash_is_refused_on_a_mac() {
    let clash = [("a/x", "etc/README"), ("b/x", "etc/readme")];
    for (renames, files) in [
        (&clash[..], &["a/x", "b/x"][..]),
        // é, composed and not.
        (&[("a/x", "\u{e9}"), ("b/x", "e\u{301}")], &["a/x", "b/x"]),
        // Onto a file that stays, and onto a directory of one.
        (&[("a/x", "ETC")], &["a/x", "etc"]),
        (&[("a/x", "ETC")], &["a/x", "etc/y"]),
        (&[("a/x", "Lib/x")], &["a/x", "lib/y"]),
    ] {
        let err = relocate(&[("rename", dict(renames))], files)
            .await
            .expect_err("refused");
        for part in ["on a Mac they are one file", files[0], files[1], "//a:t"] {
            assert!(err.contains(part), "{renames:?}: {part} is not in: {err}");
        }
    }

    for (files, says) in [
        (
            ["p/README", "p/readme"],
            "'p/README' of //a:t lands on 'README' and 'p/readme' of //a:t on 'readme': the \
             output holds README and readme,",
        ),
        (
            ["p/Lib/x", "p/lib/y"],
            "'p/Lib/x' of //a:t lands on 'Lib/x' and 'p/lib/y' of //a:t on 'lib/y': the output \
             holds Lib and lib,",
        ),
    ] {
        let moved = relocate(&[("strip_prefix", s("p"))], &files).await;
        let err = moved.expect_err("the dep has the two already");
        let says = format!(
            "{says} which are one name after Unicode normalization and case folding: on a Mac they \
             are one file, so heph refuses them there. On Linux they are two files, and this works. \
             To build it on a Mac too, rename one, or, if they are not yours to rename, leave one \
             out with `exclude`, or give it another name with `rename`"
        );
        assert!(err.ends_with(&says), "{err}");
        // Not when one of them is left out.
        relocate(&[("exclude", list(&[files[1]]))], &files)
            .await
            .expect("one is left");
    }
    relocate(&[("prefix", s("P"))], &["A/x", "A/y"])
        .await
        .expect("two files everywhere");
}

/// R4, over all the files of the dep: of one artifact, of two members of a
/// group, and an output moved onto a support file.
#[tokio::test]
async fn two_files_on_one_path_are_refused() {
    let err = relocate(
        &[("rename", dict(&[("a/x", "etc/x"), ("b/x", "./etc//x/")]))],
        &["a/x", "b/x"],
    )
    .await
    .expect_err("one artifact");
    assert!(err.contains("'a/x' of //a:t and 'b/x' of //a:t"), "{err}");
    assert!(err.contains("both land on 'etc/x'"), "{err}");

    let err = relocate(
        &[("rename", dict(&[("a/x", "etc"), ("b/x", "etc/x")]))],
        &["a/x", "b/x", "etc-other"],
    )
    .await
    .expect_err("a file under a file");
    assert!(err.contains("under the file 'etc'"), "{err}");

    let a = ("//a:x", Dep, "out/cfg");
    for (other, refused) in [
        (("//a:y", Dep, "out/cfg"), true),
        (("//a:x", Support, "cfg"), true),
        // The same file twice, and a support file where the output was.
        (("//a:x", Dep, "out/cfg"), false),
        (("//a:x", Support, "out/cfg"), false),
    ] {
        for deps in [[a, other], [other, a]] {
            let err = strip_out(&deps).await;
            assert_eq!(err.is_some(), refused, "{:?}: {err:?}", other.0);
        }
    }

    // Two fs targets only expose the workspace: one path is one file.
    let file = ("//@heph/fs:file@f=out/cfg", Dep, "out/cfg");
    let glob = ("//@heph/fs:glob@p=out", Dep, "out/cfg");
    assert_eq!(strip_out(&[file, glob]).await, None);
    assert!(strip_out(&[file, a]).await.is_some(), "an fs and another");
}

/// Every option is in the schema, documented.
#[test]
fn the_schema_lists_every_option() {
    let schema = Driver.schema();
    let fields: Vec<_> = schema.fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        fields,
        [
            "dep",
            "include",
            "exclude",
            "strip_prefix",
            "prefix",
            "rename",
            "resources"
        ]
    );
    assert!(schema.fields.iter().all(|f| !f.doc.is_empty()));
}
