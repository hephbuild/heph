#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! The go plugin finds no package in a folder that the workspace's `fs.skip`
//! names, but an import of a package there still works. `docs/GO_MODULES.md`,
//! "Folders that heph skips", has the details.
//!
//! `test_codegen_root_build_with_generated_pkg_skipped` in `codegen.rs` builds
//! an import of a *generated* package there.

mod common;

use anyhow::Context as _;
use common::{
    artifact_paths, fixture, make_workspace_fs_skip, make_workspace_fs_skip_tree_govet, require_go,
};
use futures::TryStreamExt as _;
use heph::engine::Discovery;
use heph::htmatcher::Matcher;
use heph::htpkg::PkgBuf;
use htestkit::Workspace;
use std::collections::BTreeSet;
use std::path::Path;

/// The workspace's packages in which `//<prefix>/...` finds a target.
async fn packages(ws: &Workspace, prefix: &str) -> anyhow::Result<BTreeSet<String>> {
    let below = Matcher::PackagePrefix(PkgBuf::from(prefix));
    let engine = ws.engine.clone();
    let addrs: Vec<heph::htaddr::Addr> = engine
        .query(ws.engine.new_state(), &below, Discovery::Complete)
        .try_collect()
        .await
        .with_context(|| format!("query //{prefix}/..."))?;
    let packages = addrs.iter().map(|a| a.package.to_string());
    // heph itself provides the packages under `@heph/`.
    Ok(packages.filter(|p| !p.starts_with("@heph/")).collect())
}

fn write(root: &Path, file: &str, content: &str) -> anyhow::Result<()> {
    let path = root.join(file);
    std::fs::create_dir_all(path.parent().context("a file in the workspace")?)?;
    std::fs::write(&path, content).with_context(|| format!("write {}", path.display()))
}

#[tokio::test]
async fn a_broken_module_in_a_skipped_folder_breaks_nothing() -> anyhow::Result<()> {
    require_go!();
    for skip in ["old", "old/**"] {
        let dir = fixture("simple_lib")?;
        // A `go.mod` that names no module makes the folder one more package of
        // the module around it.
        write(dir.path(), "old/mod/go.mod", "this is no go.mod {{{\n")?;
        write(dir.path(), "old/mod/x.go", "this is no Go {{{\n")?;
        let ws = make_workspace_fs_skip(dir, &[skip])?;
        let compiled = ws
            .run_matcher(&Matcher::Driver("go.compile".to_owned()))
            .await
            .with_context(|| format!("compile everything, with {skip} skipped"))?;
        assert!(!compiled.is_empty(), "{skip}");
    }
    Ok(())
}

#[tokio::test]
async fn a_query_finds_nothing_in_a_skipped_folder() -> anyhow::Result<()> {
    require_go!();
    for skip in ["cmd", "cmd/**"] {
        let dir = fixture("with_dep")?;
        write(dir.path(), "cmd/sub/sub.go", "package sub\n")?;
        let ws = make_workspace_fs_skip(dir, &[skip])?;
        assert_eq!(packages(&ws, "").await?, set(&["", "lib"]), "{skip}");
        for prefix in ["cmd", "cmd/sub"] {
            assert_eq!(packages(&ws, prefix).await?, set(&[]), "{skip} {prefix}");
        }
        assert_eq!(packages(&ws, "lib").await?, set(&["lib"]), "{skip}");
    }
    Ok(())
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

#[tokio::test]
async fn a_binary_in_a_skipped_folder_is_not_found() -> anyhow::Result<()> {
    require_go!();
    for skip in ["cmd", "cmd/**"] {
        let ws = make_workspace_fs_skip(fixture("with_dep")?, &[skip])?;
        let Err(err) = ws.run("//cmd:build@v=host").await else {
            anyhow::bail!("//cmd:build is built with {skip} skipped");
        };
        assert!(
            format!("{err:#}").contains("target not found: //cmd:build@v=host"),
            "{skip}: {err:#}"
        );
    }
    Ok(())
}

/// `fs.skip: [lib]` leaves the folder's files readable to whoever names them,
/// so a package that is checked in there can be imported.
#[tokio::test]
async fn a_checked_in_package_in_a_skipped_folder_builds_and_lints_for_an_importer()
-> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace_fs_skip_tree_govet(fixture("with_dep")?, &["lib"])?;
    let built = ws.run("//cmd:build@v=host").await?;
    assert!(!artifact_paths(&built).is_empty());
    ws.run("//cmd:lint-check").await?;
    Ok(())
}

/// The finding depends on a type from the import, so an analysis that cannot
/// load the import does not report it.
#[tokio::test]
async fn an_importer_of_a_generated_package_in_a_skipped_folder_is_linted() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("codegenroot")?;
    write(
        dir.path(),
        ".golangci.yml",
        "version: \"2\"\nlinters:\n  default: standard\n",
    )?;
    write(
        dir.path(),
        "lib/lib.go",
        "package lib\n\nimport (\n\t\"fmt\"\n\n\t\"codegenroot/genpb\"\n)\n\n\
         func Greeting() string {\n\treturn fmt.Sprintf(\"%d\", genpb.GeneratedVar)\n}\n",
    )?;
    let ws = make_workspace_fs_skip_tree_govet(dir, &["genpb/**"])?;
    let Err(err) = ws.run("//lib:lint-check").await else {
        anyhow::bail!("the finding is lost");
    };
    assert!(
        format!("{err:#}").contains("genpb.GeneratedVar of wrong type string"),
        "{err:#}"
    );
    Ok(())
}

/// `fs.skip: ["lib/**"]` hides the files themselves from the go plugin and from
/// everything else, so a package that is checked in there cannot be imported.
/// The error is the one from Go, and it names the import.
#[tokio::test]
async fn an_import_of_hidden_files_fails_naming_it() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace_fs_skip(fixture("with_dep")?, &["lib/**"])?;
    let Err(err) = ws.run("//cmd:build@v=host").await else {
        anyhow::bail!("//cmd:build is built without its import");
    };
    assert!(
        format!("{err:#}").contains("could not import example.com/with_dep/lib"),
        "{err:#}"
    );
    Ok(())
}
