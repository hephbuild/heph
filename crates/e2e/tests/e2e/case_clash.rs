//! Two names in one sandbox that are one file on a Mac: two inputs of a
//! target, two of its tools, or an input and an output. On a Mac heph refuses
//! them before the target runs. On Linux they are two files, and each arrives
//! with its own bytes. The unit tests of `hcore::case_clash` and `OutputClaims`
//! cover which names clash.

#![expect(
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;

use common::Workspace;

/// `//lib/one:h` writes a file at `one` and `//lib/two:h` one at `two`. Each file
/// is a script that prints the package it comes from. `//app:use` takes both as
/// `kind` and runs `run`.
fn workspace(one: &str, two: &str, kind: &str, run: &str) -> Workspace {
    let ws = Workspace::new();
    for (pkg, to) in [("lib/one", one), ("lib/two", two)] {
        ws.write_build_file(
            pkg,
            &format!(
                r#"target(name = "made", driver = "bash", out = "x", run = "printf 'echo {pkg}\n' > $OUT; chmod +x $OUT")
heph.relocate.files(name = "h", deps = [":made"], rename = {{"{pkg}/x": "{to}"}})
"#
            ),
        );
    }
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "use", driver = "bash", {kind} = ["//lib/one:h", "//lib/two:h"], out = "r.txt",
       run = "echo it ran >&2; {run}")
"#
        ),
    );
    ws
}

async fn refusal(ws: &Workspace) -> String {
    match ws.run("//app:use").await {
        Ok(_) => panic!("//app:use must fail"),
        Err(e) => format!("{e:#}"),
    }
}

/// What `//app:use` makes.
async fn made(ws: &Workspace) -> String {
    let made = ws.run("//app:use").await;
    common::artifact_string(&made.expect("two files on Linux"))
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "a Mac refuses such names")]
async fn two_inputs_and_two_tools_are_two_files_on_linux() {
    for (one, two, kind, run) in [
        (
            "include/A.h",
            "include/a.h",
            "deps",
            "cat ../include/A.h ../include/a.h > $OUT",
        ),
        (
            "Include/x.h",
            "include/x.h",
            "deps",
            "cat ../Include/x.h ../include/x.h > $OUT",
        ),
        ("one/Fmt", "two/fmt", "tools", "Fmt > $OUT; fmt >> $OUT"),
        // Of two tools the folders may be one on a Mac, too.
        ("Bin/one", "bin/two", "tools", "one > $OUT; two >> $OUT"),
    ] {
        let made = made(&workspace(one, two, kind, run)).await;
        let want = if kind == "deps" { "echo " } else { "" };
        let want = format!("{want}lib/one\n{want}lib/two\n");
        assert!(made.contains(&want), "{one} {two}: {made}");
    }
}

/// `sed` reads the input while the shell writes the output beside it.
#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "a Mac refuses such names")]
async fn an_output_beside_an_input_is_another_file_on_linux() {
    for out in ["Docs/readme.md", "docs/readme.md", "docs/", "docs/*.md"] {
        let dir = out.split('/').next().expect("a folder");
        let run = format!("mkdir -p {dir}; sed s/a/b/ Docs/README.md > {dir}/readme.md");
        let made = made(&reads_and_writes(out, &run)).await;
        assert!(made.contains("baa"), "{out}: {made}");
        assert!(!made.contains("aaa"), "{out}: {made}");
    }
}

/// The shape of a vendor's SDK. One target makes a folder with such names. A
/// second exposes one program of it, with the folder as its support files. A
/// third takes that program as a tool. The test covers a cold build, the local
/// cache and a remote cache.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(target_os = "macos", ignore = "a Mac refuses such names")]
async fn a_tool_brings_a_folder_with_both_files_on_linux() {
    let root = hcore::fsutil::tempdir().expect("a directory");
    let remote = hcore::fsutil::tempdir().expect("a directory");
    std::fs::create_dir(root.path().join("p")).expect("the package");
    // The numbers differ on every run, so they show what came from a cache.
    std::fs::write(
        root.path().join("p/BUILD"),
        r#"
target(name = "install", driver = "bash", out = "sdk/", run = [
    "mkdir -p sdk/bin sdk/terminfo/2",
    "printf upper$RANDOM$RANDOM > sdk/terminfo/2/2621A",
    "printf lower$RANDOM$RANDOM > sdk/terminfo/2/2621a",
    "echo 'echo the cli' > sdk/bin/cli; chmod +x sdk/bin/cli",
])
target(name = "sdk", driver = "bash", deps = ":install", run = "true",
       out = "sdk/bin/cli", support_files = "sdk/")
target(name = "use", driver = "bash", tools = ":sdk", out = "r", cache = False,
       run = "(cli; cat $TOOL_ROOT/sdk/terminfo/2/2621A $TOOL_ROOT/sdk/terminfo/2/2621a) > $OUT")
"#,
    )
    .expect("the BUILD file");
    let uri = format!("file://{}", remote.path().display());
    let build = || async {
        let engine = common::build_engine(root.path(), &uri);
        common::run_drain(&engine, "//p:use").await
    };
    let cold = build().await;
    assert!(cold.contains("the cli\nupper"), "{cold}");
    assert!(cold.contains("lower"), "{cold}");
    assert_eq!(build().await, cold, "from the local cache");
    let home = heph::engine::HomeDir::for_tests(root.path());
    for kept in ["cache", "stage"] {
        let kept = home.join(kept);
        hcore::fsutil::remove_dir_all(&kept).expect("nothing is left here");
    }
    assert_eq!(build().await, cold, "from the remote cache");
}

#[tokio::test]
#[cfg_attr(target_os = "linux", ignore = "Linux takes such names")]
async fn two_deps_with_one_file_are_refused_on_a_mac() {
    let ws = workspace("include/A.h", "include/a.h", "deps", "touch $OUT");
    let err = refusal(&ws).await;
    for part in [
        "the sandbox holds include/A.h of //lib/one:h",
        "and include/a.h of //lib/two:h",
        "on a Mac they are one file",
        "On Linux they are two files, and this works",
        "rename one, or, if they are not yours to rename, do not take both",
    ] {
        assert!(err.contains(part), "{part} is not in: {err}");
    }
    assert!(!err.contains("it ran"), "{err}");
}

#[tokio::test]
#[cfg_attr(target_os = "linux", ignore = "Linux takes such names")]
async fn two_deps_with_one_folder_are_refused_on_a_mac() {
    let ws = workspace("Include/x.h", "include/y.h", "deps", "touch $OUT");
    let err = refusal(&ws).await;
    let want = "holds Include (in Include/x.h of //lib/one:h) and include (in include/y.h of \
                //lib/two:h)";
    assert!(err.contains(want), "{err}");
}

/// The error of `//app:use`, which `build` declares, names each of `parts`.
async fn refused_with(build: &str, parts: &[&str]) -> String {
    let ws = Workspace::new();
    ws.write_build_file("app", build);
    let err = refusal(&ws).await;
    for part in parts {
        assert!(err.contains(part), "{part} is not in: {err}");
    }
    assert!(err.contains("on a Mac they are one file"), "{err}");
    err
}

/// Two inputs, whose names a matrix has as an axis.
#[tokio::test]
#[cfg_attr(target_os = "linux", ignore = "Linux takes such names")]
async fn two_cells_of_a_matrix_with_one_file_are_refused_on_a_mac() {
    let err = refused_with(
        r#"
CELLS= heph.core.matrix(
    axes = {"n": [1, 2], "ext": ["h"]},
    cell = lambda n, ext: target(name = "made%s" % n, driver = "bash", run = "touch $OUT",
                                 out = ("A." if n == 1 else "a.") + ext),
)
target(name = "use", driver = "bash", deps = [":made%s" % c.axes["n"] for c in CELLS.cells],
       out = "r.txt", run = "echo it ran >&2; touch $OUT")
"#,
        &["app/A.h of //app:made1", "app/a.h of //app:made2"],
    )
    .await;
    assert!(!err.contains("it ran"), "{err}");
}

/// Two outputs, which a `def` has as the default of a parameter.
#[tokio::test]
#[cfg_attr(target_os = "linux", ignore = "Linux takes such names")]
async fn two_names_of_a_default_with_one_file_are_refused_on_a_mac() {
    refused_with(
        r#"
def make(name, out = ["Out.txt", "out.txt"]):
    target(name = name, driver = "bash", out = out, run = "touch $OUT")

make("use")
"#,
        &["app/Out.txt and app/out.txt"],
    )
    .await;
}

/// The tools of a target are linked into one folder, so two tools from different
/// folders can clash.
#[tokio::test]
#[cfg_attr(target_os = "linux", ignore = "Linux takes such names")]
async fn two_tools_with_one_name_are_refused_on_a_mac() {
    let err = refusal(&workspace("one/Fmt", "two/fmt", "tools", "touch $OUT")).await;
    let want = "the folder of the target's tools holds Fmt of //lib/one:h and fmt of //lib/two:h";
    assert!(err.contains(want), "{err}");
}

/// `//app:use` reads the source file `Docs/README.md` and writes `out`.
fn reads_and_writes(out: &str, run: &str) -> Workspace {
    let ws = Workspace::new();
    ws.write_file("app/Docs/README.md", "aaa\n");
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "use", driver = "bash", out = "{out}",
       deps = "//@heph/fs:file@f=app/Docs/README.md",
       run = "echo it ran >&2; {run}")
"#
        ),
    );
    ws
}

/// Without the refusal, the shell on a Mac empties the staged input before `sed`
/// reads it, and the target passes with an empty output.
#[tokio::test]
#[cfg_attr(target_os = "linux", ignore = "Linux takes such names")]
async fn an_output_that_is_an_input_is_refused_on_a_mac() {
    let run = "sed s/a/b/ Docs/README.md > Docs/readme.md";
    let err = refusal(&reads_and_writes("Docs/readme.md", run)).await;
    for part in [
        "//app:use",
        "holds app/Docs/README.md of //@heph/fs:file@",
        "an input, and app/Docs/readme.md of its outputs",
        "on a Mac they are one file",
        "do not take that input",
    ] {
        assert!(err.contains(part), "{part} is not in: {err}");
    }
    assert!(!err.contains("it ran"), "{err}");

    // One folder on a Mac.
    let run = "mkdir -p docs; touch docs/b.md";
    for out in ["docs/b.md", "docs/", "docs/*.md"] {
        let err = refusal(&reads_and_writes(out, run)).await;
        assert!(err.contains("and app/docs"), "{out}: {err}");
        assert!(!err.contains("it ran"), "{out}: {err}");
    }
}

/// An output with the exact spelling of an input is accepted. The target writes
/// over the input, and the output holds what the target wrote.
#[tokio::test]
async fn an_output_spelled_as_an_input_is_taken() -> anyhow::Result<()> {
    for out in ["Docs/README.md", "Docs/", "Docs/*.md"] {
        reads_and_writes(out, "sed -i.bak s/a/b/ Docs/README.md; rm Docs/*.bak")
            .run("//app:use")
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn names_that_differ_in_more_than_case_are_taken() -> anyhow::Result<()> {
    for kind in ["deps", "tools"] {
        workspace("Include/A.h", "Include/a.hpp", kind, "touch $OUT")
            .run("//app:use")
            .await?;
    }
    Ok(())
}
