//! Two inputs of one target whose names are one file on a Mac: refused before
//! the target runs, on every system. Which names those are is the unit tests'
//! (`hcore::case_clash`, `OutputClaims`).

#![expect(
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;

use common::Workspace;

/// `//lib/one:h` and `//lib/two:h` put a file each at these places of
/// `//include`, and `//app:use` takes both as `kind`.
fn workspace(one: &str, two: &str, kind: &str) -> Workspace {
    let ws = Workspace::new();
    for (pkg, to) in [("lib/one", one), ("lib/two", two)] {
        ws.write_build_file(
            pkg,
            &format!(
                r#"target(name = "made", driver = "bash", out = "x", run = "printf 'echo {pkg}' > $OUT; chmod +x $OUT")
heph.relocate.files(name = "h", deps = [":made"], rename = {{"{pkg}/x": "{to}"}})
"#
            ),
        );
    }
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "use", driver = "bash", {kind} = ["//lib/one:h", "//lib/two:h"], out = "r.txt",
       run = "echo it ran >&2; touch $OUT")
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

#[tokio::test]
async fn two_deps_with_one_file_on_a_mac_are_refused() {
    let err = refusal(&workspace("include/A.h", "include/a.h", "deps")).await;
    for part in [
        "the sandbox holds include/A.h of //lib/one:h",
        "and include/a.h of //lib/two:h",
        "on a Mac they are one file",
        "Rename one, or, if they are not yours to rename, do not take both",
    ] {
        assert!(err.contains(part), "{part} is not in: {err}");
    }
    assert!(!err.contains("it ran"), "{err}");
}

#[tokio::test]
async fn two_deps_with_one_folder_on_a_mac_are_refused() {
    let err = refusal(&workspace("Include/x.h", "include/y.h", "deps")).await;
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
async fn two_cells_of_a_matrix_with_one_file_on_a_mac_are_refused() {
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
async fn two_names_of_a_default_with_one_file_on_a_mac_are_refused() {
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

/// The tools of a target are linked into one folder, whatever theirs are.
#[tokio::test]
async fn two_tools_with_one_name_on_a_mac_are_refused() {
    let err = refusal(&workspace("one/Fmt", "two/fmt", "tools")).await;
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

/// On a Mac the shell empties the staged input before `sed` reads it, and the
/// target passes with an empty output.
#[tokio::test]
async fn an_output_that_is_an_input_on_a_mac_is_refused() {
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

/// Written over the input it is spelled as, the output is the target's.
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
        workspace("Include/A.h", "Include/a.hpp", kind)
            .run("//app:use")
            .await?;
    }
    Ok(())
}
