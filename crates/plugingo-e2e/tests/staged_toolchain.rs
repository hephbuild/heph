//! A Go **tree** toolchain staged the way every Go consumer stages it: a tool,
//! read-only, one line per file (I3). Does its `go` report the GOROOT the
//! managed drivers compute by arithmetic, and does the `std:install` prelude,
//! which asks `go env GOROOT` instead, agree (I7)?
//!
//! `cmd/go` finds its GOROOT from its own executable path. Linux reads that
//! path from `/proc/self/exe`, symlinks resolved, so a `go` linked *out of* the
//! tree lands in the stage, holds no `pkg/tool`, and fails; macOS reports the
//! path as executed. A layout that works on one OS and fails on the other is
//! the failure this pins, so the test runs on every platform CI has (the
//! `ci-go-smoke` profile names this binary).
//!
//! The tree is taken from the host GOROOT: `bin/go` and `bin/gofmt` are the
//! tool's outputs, as the pinned SDK's are, and `go.env`, `VERSION` and one file
//! of `pkg/tool/<platform>` are its `support_files`. `go env GOROOT` needs no
//! more of a GOROOT than a `pkg/tool` directory, so the rest stays behind.
//!
//! It runs once in the OS sandbox and once under FUSE, where the host can mount.

mod common;

use anyhow::Context as _;
use heph::pluginbuildfile;
use heph::pluginexec;
use htestkit::{Workspace, WorkspaceBuilder};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const TOOLCHAIN_PKG: &str = "tc";

/// `go env GOROOT` of the `go` on heph's own `PATH`: where the tree comes from.
fn host_goroot() -> anyhow::Result<PathBuf> {
    let out = std::process::Command::new("go")
        .args(["env", "GOROOT"])
        .output()
        .context("run go env GOROOT")?;
    anyhow::ensure!(out.status.success(), "go env GOROOT: {out:?}");
    let root = String::from_utf8(out.stdout).context("GOROOT is not UTF-8")?;
    Ok(PathBuf::from(root.trim()))
}

/// `pkg/tool/<platform>` and its smallest file: one is enough to make the
/// directory a GOROOT to `cmd/go`, and the rest is tens of megabytes.
fn smallest_pkg_tool(goroot: &Path) -> anyhow::Result<(String, String)> {
    let tool = goroot.join("pkg/tool");
    let mut platforms: Vec<_> = std::fs::read_dir(&tool)
        .with_context(|| format!("read {}", tool.display()))?
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    platforms.sort();
    let platform = platforms
        .into_iter()
        .next()
        .with_context(|| format!("{} holds no platform directory", tool.display()))?;
    let dir = tool.join(&platform);
    let file = std::fs::read_dir(&dir)
        .with_context(|| format!("read {}", dir.display()))?
        .filter_map(Result::ok)
        .filter_map(|e| Some((e.metadata().ok()?.len(), e.file_name())))
        .filter(|(len, _)| *len > 0)
        .min()
        .map(|(_, name)| name.to_string_lossy().into_owned())
        .with_context(|| format!("{} holds no file", dir.display()))?;
    Ok((platform, file))
}

/// The toolchain target: a tree, shaped as the pinned SDK's is, each tool its
/// own output group (a tool reference holds every group it selects to one file).
fn toolchain_build(goroot: &Path) -> anyhow::Result<String> {
    let (platform, file) = smallest_pkg_tool(goroot)?;
    let g = goroot.display();
    Ok(format!(
        r#"target(
    name = "go",
    driver = "bash",
    run = [
        "mkdir -p go/bin go/pkg/tool/{platform}",
        "cp '{g}/bin/go' go/bin/go",
        "cp '{g}/bin/gofmt' go/bin/gofmt",
        "cp '{g}/pkg/tool/{platform}/{file}' go/pkg/tool/{platform}/{file}",
        "cp '{g}/go.env' go/go.env",
        "cp '{g}/VERSION' go/VERSION",
    ],
    out = {{"go": "go/bin/go", "gofmt": "go/bin/gofmt"}},
    support_files = ["go/pkg/", "go/go.env", "go/VERSION"],
)
"#
    ))
}

/// The consumer: takes the toolchain in the tool group `go`, as `std:install`
/// does, and reports each spelling's answer as `key=value` lines. `canon`
/// resolves symlinks, because Linux reports GOROOT that way and macOS does not
/// (its temp directory is under `/var`, a link to `/private/var`).
fn consumer_build() -> String {
    let probe_env = plugin_go::plugingo::go_probe_env_shell();
    let prelude = plugin_go::plugingo::go_run_prelude().join("\n");
    format!(
        r#"target(
    name = "probe",
    driver = "bash",
    tools = {{"go": ["//{TOOLCHAIN_PKG}:go"]}},
    out = "report.txt",
    cache = False,
    run = r"""
set -eu
canon() {{ if [ -d "$1" ]; then (cd "$1" && pwd -P); else echo "missing:$1"; fi; }}
emit() {{ printf '%s=%s\n' "$1" "$2" >> report.txt; }}
: > report.txt
tree="$TOOL_GO_ROOT/go/bin/go"
link=""
n=0
for t in $TOOL_GO; do n=$((n+1)); case "${{t##*/}}" in go) link="$t";; esac; done
emit tool_files "$n"
emit arithmetic_raw "$TOOL_GO_ROOT/go"
emit arithmetic "$(canon "$TOOL_GO_ROOT/go")"
emit tree_go_is_symlink "$(if [ -L "$tree" ]; then echo yes; else echo no; fi)"
emit tree_go_is_file "$(if [ -f "$tree" ]; then echo yes; else echo no; fi)"
emit pkg_tool_is_dir "$(if [ -d "$TOOL_GO_ROOT/go/pkg/tool" ]; then echo yes; else echo no; fi)"
emit link "$link"
emit on_path "$(command -v go)"
raw="$({probe_env} "$tree" env GOROOT)"
emit by_tree_raw "$raw"
emit by_tree "$(canon "$raw")"
raw="$({probe_env} "$link" env GOROOT)"
emit by_link_raw "$raw"
emit by_link "$(canon "$raw")"
raw="$({probe_env} go env GOROOT)"
emit by_path_raw "$raw"
emit by_path "$(canon "$raw")"
raw="$(
{prelude}
printf '%s' "$GOROOT"
)"
emit prelude_raw "$raw"
emit prelude "$(canon "$raw")"
"""
)
"#
    )
}

fn workspace(fuse: bool) -> anyhow::Result<Workspace> {
    let mut b = WorkspaceBuilder::new()?;
    if fuse {
        b = b.with_fuse();
    }
    b.with_provider(|init| {
        Box::new(pluginbuildfile::Provider::new(
            init.root.to_path_buf(),
            init.runtime.clone(),
            std::sync::Arc::clone(&init.functions),
        ))
    })
    .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
    .build()
}

/// Build the consumer in `ws` and check every spelling against the arithmetic.
async fn assert_goroot_agrees(ws: &Workspace, goroot: &Path, leg: &str) -> anyhow::Result<()> {
    ws.write_build_file(TOOLCHAIN_PKG, &toolchain_build(goroot)?);
    ws.write_build_file("use", &consumer_build());
    let result = ws
        .run("//use:probe")
        .await
        .with_context(|| format!("{leg}: build //use:probe"))?;
    let report = common::artifact_string(&result);
    eprintln!("{leg}:\n{report}");
    let r: BTreeMap<&str, &str> = report.lines().filter_map(|l| l.split_once('=')).collect();
    let get = |k: &str| r.get(k).copied().unwrap_or("<absent>");

    assert_eq!(get("tool_files"), "2", "{leg}: go and gofmt\n{report}");
    // I3: per-file staging puts `go` inside the tree, never a link out of it.
    assert_eq!(get("tree_go_is_file"), "yes", "{leg}\n{report}");
    assert_eq!(
        get("tree_go_is_symlink"),
        "no",
        "{leg}: the tree's go must be a file in the tree, not a link out of it\n{report}"
    );
    let link = get("link");
    assert!(link.ends_with("/bin/go"), "{leg}: $TOOL_GO's go\n{report}");
    assert_ne!(
        link,
        format!("{}/bin/go", get("arithmetic_raw")),
        "{leg}: $TOOL_GO names exec's flattened bin/go, not the tree's\n{report}"
    );
    assert_eq!(
        get("on_path"),
        link,
        "{leg}: `go` on PATH is the staged tool\n{report}"
    );

    // Checked inside the run: the sandbox may be gone by the time the test
    // reads the report (it is on linux).
    let arithmetic = get("arithmetic");
    assert!(
        !arithmetic.starts_with("missing:") && get("pkg_tool_is_dir") == "yes",
        "{leg}: the staged tree is no GOROOT\n{report}"
    );
    for spelling in ["by_tree", "by_link", "by_path", "prelude"] {
        assert_eq!(
            get(spelling),
            arithmetic,
            "{leg}: {spelling} disagrees with the arithmetic GOROOT\n{report}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn staged_tree_go_reports_its_goroot() -> anyhow::Result<()> {
    common::require_go!();
    let goroot = host_goroot()?;

    let os = workspace(false)?;
    assert_goroot_agrees(&os, &goroot, "OS sandbox").await?;

    // FUSE is not on every host CI has (no macFUSE on a macOS runner), which
    // is the one skip. On Linux the support check opens `/dev/fuse`, so where
    // it says FUSE is there, a workspace that fails to build is a failure:
    // skipping it would let the FUSE leg go untested while reading as a pass.
    // On macOS the check only sees macFUSE's bundle, and the mount is what
    // finds out whether its kernel extension is loaded, so a failed mount
    // there is still "unavailable".
    match heph::sandboxfuse::support_check() {
        heph::sandboxfuse::FuseSupport::Unavailable(reason) => {
            eprintln!("skipping the FUSE leg: {reason}");
        }
        heph::sandboxfuse::FuseSupport::Available => match workspace(true) {
            Ok(fuse) => assert_goroot_agrees(&fuse, &goroot, "FUSE").await?,
            Err(e) if cfg!(target_os = "macos") => {
                eprintln!(
                    "skipping the FUSE leg: macFUSE is installed but the mount failed: {e:#}"
                );
            }
            Err(e) => {
                return Err(e.context("FUSE is available, but the FUSE workspace failed to build"));
            }
        },
    }
    Ok(())
}
