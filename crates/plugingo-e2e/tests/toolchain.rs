//! The Go toolchain as a tool (spec "the Go toolchain is a tool, not a dep"):
//! `gotool` naming a target, in both shapes the contract allows, the contract's
//! errors as `heph run` reports them, and the probe environment.
//!
//! A launcher here is a `bash` target whose one output `bin/go` is a script
//! `exec`ing the host Go, which is what a hostbin or nix wrapper is. Some
//! launchers also append one line per invocation to a log outside the sandbox
//! (`<tag> <GOROOT or unset> <GOTOOLCHAIN or unset> <cwd> <args>`), so a test
//! can see which `go` ran, how often, and with which GOROOT.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

mod common;

use anyhow::Context as _;
use common::{
    HERMETIC_GO, artifact_bytes, artifact_string, make_workspace, make_workspace_with_gotool,
    require_go,
};
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use htestkit::Workspace;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What the app built by [`write_app`] prints.
const GREETING: &str = "HELLO FROM A TOOLCHAIN TARGET";
/// The app's binary, for the host variant.
const BUILD: &str = "//app:build@v=host";
/// The `gotool` of the tests that declare their toolchain at `//tools:go`.
const TOOLS_GO: &str = "//tools:go";

/// The host Go's GOROOT, as the host `go` reports it.
fn host_goroot() -> anyhow::Result<String> {
    let out = std::process::Command::new("go")
        .args(["env", "GOROOT"])
        .output()
        .context("run go env GOROOT")?;
    anyhow::ensure!(out.status.success(), "go env GOROOT failed: {out:?}");
    let goroot = String::from_utf8(out.stdout)?.trim().to_string();
    anyhow::ensure!(!goroot.is_empty(), "go env GOROOT printed nothing");
    Ok(goroot)
}

/// A module with a `main` package that imports std (`fmt`, `strings`), so its
/// build needs `std:install`, `_golist`, compile and link.
fn write_app(root: &Path) -> anyhow::Result<()> {
    std::fs::write(root.join("go.mod"), "module example.com/tc\n\ngo 1.21\n")?;
    std::fs::create_dir_all(root.join("app"))?;
    std::fs::write(
        root.join("app/main.go"),
        "package main\n\nimport (\n\t\"fmt\"\n\t\"strings\"\n)\n\n\
         func main() { fmt.Print(strings.ToUpper(\"hello from a toolchain target\")) }\n",
    )?;
    Ok(())
}

/// `content` as a Starlark string literal. ASCII only, which is all these
/// BUILD files hold: Rust's `Debug` escapes are Starlark's for ASCII.
fn star(content: &str) -> String {
    format!("{content:?}")
}

/// `run` lines as a Starlark list.
fn star_list(lines: &[String]) -> String {
    let items: Vec<String> = lines.iter().map(|l| star(l)).collect();
    format!("[{}]", items.join(", "))
}

/// A log the launchers of one test append to, and its lines.
struct Log(PathBuf);

impl Log {
    fn new(dir: &Path) -> Self {
        Self(dir.join("go-invocations.log"))
    }

    /// Every logged invocation, split into its five fields.
    fn lines(&self) -> anyhow::Result<Vec<Invocation>> {
        let raw = match std::fs::read_to_string(&self.0) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| format!("read {}", self.0.display())),
        };
        raw.lines()
            .map(|l| {
                let mut f = l.splitn(5, ' ');
                let mut next = || f.next().unwrap_or("").to_string();
                Ok(Invocation {
                    tag: next(),
                    goroot: next(),
                    gotoolchain: next(),
                    cwd: next(),
                    args: next(),
                })
            })
            .collect()
    }
}

/// One logged `go` invocation.
#[derive(Debug, Clone)]
struct Invocation {
    tag: String,
    /// `GOROOT` as the launcher saw it, `unset` when it was not set.
    goroot: String,
    gotoolchain: String,
    cwd: String,
    args: String,
}

impl Invocation {
    fn is_probe(&self) -> bool {
        self.args == "env GOROOT GOVERSION"
    }
}

/// A `bash` target `name` whose one output `bin/go` is a launcher script
/// `exec`ing `<goroot>/bin/go`. With `log`, it first appends an [`Invocation`]
/// line tagged `tag` to it.
fn launcher_target(name: &str, goroot: &str, log: Option<(&str, &Log)>) -> String {
    let mut lines = vec![
        "mkdir -p bin".to_string(),
        "cat > bin/go <<'EOF'".to_string(),
        "#!/bin/sh".to_string(),
    ];
    if let Some((tag, log)) = log {
        lines.push(format!(
            "echo \"{tag} ${{GOROOT-unset}} ${{GOTOOLCHAIN-unset}} $PWD $*\" >> '{}'",
            log.0.display()
        ));
    }
    lines.extend([
        format!("exec '{goroot}/bin/go' \"$@\""),
        "EOF".to_string(),
        "chmod +x bin/go".to_string(),
    ]);
    format!(
        "target(name = {}, driver = \"bash\", out = [\"bin/go\"], run = {})\n",
        star(name),
        star_list(&lines)
    )
}

fn write_build(root: &Path, pkg: &str, content: &str) -> anyhow::Result<()> {
    let dir = root.join(pkg);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    std::fs::write(dir.join("BUILD"), content).with_context(|| format!("write {pkg}/BUILD"))
}

/// Run the binary `addr` builds and return what it prints.
async fn run_binary(ws: &Workspace, addr: &str) -> anyhow::Result<String> {
    use std::os::unix::fs::PermissionsExt as _;
    let bytes = artifact_bytes(&*ws.run(addr).await?);
    let dir = tempfile::tempdir()?;
    let bin = dir.path().join("bin");
    std::fs::write(&bin, bytes)?;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))?;
    let out = std::process::Command::new(&bin)
        .output()
        .with_context(|| format!("running the binary {addr} built"))?;
    anyhow::ensure!(out.status.success(), "{addr}'s binary failed: {out:?}");
    Ok(String::from_utf8(out.stdout)?)
}

/// `addr`'s failure as `heph run` reports it. A success is an error.
async fn run_err(ws: &Workspace, addr: &str) -> anyhow::Result<String> {
    match ws.run(addr).await {
        Ok(_) => anyhow::bail!("{addr} built, but it should have failed"),
        Err(e) => Ok(format!("{e:#}")),
    }
}

/// The probe of `toolchain` for a consumer with no runner (D29).
fn probe_addr(toolchain: &str) -> anyhow::Result<String> {
    let tool = heph::htaddr::parse_addr(toolchain)?.format();
    Ok(Addr::new(
        PkgBuf::from("@heph/go/probe"),
        "goroot".to_string(),
        BTreeMap::from([
            ("tool".to_string(), tool),
            ("runner".to_string(), "local".to_string()),
        ]),
    )
    .format())
}

/// The record `toolchain`'s probe wrote (D32).
async fn probe_record(ws: &Workspace, toolchain: &str) -> anyhow::Result<serde_json::Value> {
    let addr = probe_addr(toolchain)?;
    let raw = artifact_string(&*ws.run(&addr).await.with_context(|| format!("run {addr}"))?);
    serde_json::from_str(&raw).with_context(|| format!("{addr} wrote {raw:?}"))
}

/// `//@heph/go/std:install` for the host variant.
fn std_install_addr() -> Addr {
    Addr::new(
        PkgBuf::from("@heph/go/std"),
        "install".to_string(),
        BTreeMap::from([
            ("v".to_string(), "host".to_string()),
            ("vp".to_string(), String::new()),
        ]),
    )
}

async fn hashin(ws: &Workspace, addr: &str) -> anyhow::Result<String> {
    Ok(ws
        .engine
        .clone()
        .meta(ws.engine.new_state(), &heph::htaddr::parse_addr(addr)?)
        .await?
        .hashin)
}

/// A second GOROOT at `<dir>/goroot2`, a copy of the host `go` in its `bin/`
/// and links to the rest of the host GOROOT: `go env GOROOT` run from it
/// answers `<dir>/goroot2`, on Linux (`/proc/self/exe` is the copy) and macOS
/// (the path as executed) alike. Two launchers then name two GOROOTs without a
/// second Go.
fn second_goroot(dir: &Path, host: &str) -> anyhow::Result<String> {
    let root = dir.join("goroot2");
    std::fs::create_dir_all(root.join("bin"))?;
    std::fs::copy(Path::new(host).join("bin/go"), root.join("bin/go"))
        .context("copy the host go")?;
    for entry in std::fs::read_dir(host).with_context(|| format!("read {host}"))? {
        let entry = entry?;
        if entry.file_name() == "bin" {
            continue;
        }
        std::os::unix::fs::symlink(entry.path(), root.join(entry.file_name()))
            .with_context(|| format!("link {}", entry.path().display()))?;
    }
    let root = root.to_str().context("non-UTF-8 tempdir")?.to_string();
    let out = std::process::Command::new(format!("{root}/bin/go"))
        .args(["env", "GOROOT"])
        .env_remove("GOROOT")
        .output()?;
    anyhow::ensure!(
        String::from_utf8(out.stdout)?.trim() == root,
        "the second GOROOT's go does not report it: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(root)
}

/// A hand-written `_golist` of std's `fmt` through `toolchain`, reading its
/// probe as the provider's own consumers do: a Go consumer whose toolchain is
/// not the plugin's `gotool`, which is the only way one request holds two.
fn golist_target(name: &str, toolchain: &str) -> anyhow::Result<String> {
    Ok(format!(
        "target(\n    name = {name},\n    driver = \"go.golist\",\n    import_path = \"fmt\",\n    \
         goos = {goos},\n    goarch = {goarch},\n    go_version = {toolchain},\n    \
         toolchain_probe = {probe},\n    \
         out = {{\"pkg\": [\"package.bin\"], \"addrs\": [\"package_addrs.bin\"]}},\n)\n",
        name = star(name),
        goos = star(hcore::htplatform::os()),
        goarch = star(hcore::htplatform::arch()),
        toolchain = star(toolchain),
        probe = star(&format!("${{runtime_read:{}}}", probe_addr(toolchain)?)),
    ))
}

/// The reported bug: `gotool` names a target whose only output is `bin/go`, a
/// launcher script. Read-only staging links that output as a `bin` directory,
/// and the old `std:install` prelude took the directory for a GOROOT tree and
/// ran `bin/bin/go`. Every stage of a binary's build now runs through it.
#[tokio::test]
async fn gotool_target_launcher_installs_std_and_builds() -> anyhow::Result<()> {
    require_go!();
    let goroot = host_goroot()?;
    launcher_builds(&launcher_target("go", &goroot, None)).await
}

/// A `bash` target `name` writing each `(path, program)` of `files` as a
/// launcher script `exec`ing `<goroot>/bin/<program>`, with `out` (Starlark)
/// as its outputs.
fn launcher_files_target(name: &str, goroot: &str, files: &[(&str, &str)], out: &str) -> String {
    let mut lines = Vec::new();
    for (path, program) in files {
        if let Some((dir, _)) = path.rsplit_once('/') {
            lines.push(format!("mkdir -p {dir}"));
        }
        lines.extend([
            format!("cat > {path} <<'EOF'"),
            "#!/bin/sh".to_string(),
            format!("exec '{goroot}/bin/{program}' \"$@\""),
            "EOF".to_string(),
            format!("chmod +x {path}"),
        ]);
    }
    format!(
        "target(name = {}, driver = \"bash\", out = {out}, run = {})\n",
        star(name),
        star_list(&lines)
    )
}

/// `std:install` alone (where the reported bug failed), then a binary built
/// and run, through the launcher toolchain `toolchain` (a BUILD file body for
/// `//tools`), and its probe's record.
async fn launcher_builds(toolchain: &str) -> anyhow::Result<()> {
    let goroot = host_goroot()?;
    let dir = hcore::fsutil::tempdir()?;
    write_app(dir.path())?;
    write_build(dir.path(), "tools", toolchain)?;
    let ws = make_workspace_with_gotool(dir, TOOLS_GO)?;
    let std = ws
        .run_addr(std_install_addr())
        .await
        .context("std:install through a launcher toolchain")?;
    assert!(
        !artifact_bytes(&std).is_empty(),
        "std:install wrote nothing"
    );
    assert_eq!(run_binary(&ws, BUILD).await?, GREETING);
    let record = probe_record(&ws, TOOLS_GO).await?;
    assert_eq!(
        record.get("shape").and_then(|v| v.as_str()),
        Some("launcher"),
        "{record}"
    );
    assert_eq!(
        record.get("goroot").and_then(|v| v.as_str()),
        Some(goroot.as_str()),
        "{record}"
    );
    Ok(())
}

/// The reported bug's family: a launcher whose one output is a flat `go` at
/// the package root (`out = "go"`), not under `bin/`.
#[tokio::test]
async fn gotool_target_flat_go_launcher_installs_std_and_builds() -> anyhow::Result<()> {
    require_go!();
    let goroot = host_goroot()?;
    launcher_builds(&launcher_files_target(
        "go",
        &goroot,
        &[("go", "go")],
        "\"go\"",
    ))
    .await
}

/// The reported bug's family: a launcher staging `bin/go` and `bin/gofmt`,
/// each its own output group. `go` is found by name among the files, and
/// `gofmt` is never taken for it.
#[tokio::test]
async fn gotool_target_go_and_gofmt_launcher_installs_std_and_builds() -> anyhow::Result<()> {
    require_go!();
    let goroot = host_goroot()?;
    launcher_builds(&launcher_files_target(
        "go",
        &goroot,
        &[("bin/go", "go"), ("bin/gofmt", "gofmt")],
        "{\"go\": [\"bin/go\"], \"gofmt\": [\"bin/gofmt\"]}",
    ))
    .await
}

/// Target mode, tree shape: `gotool` names the pinned SDK target, which
/// declares `support_files`, so it is read as a tree and GOROOT is path
/// arithmetic. Its probe records `tree` and runs nothing.
#[tokio::test]
async fn gotool_target_tree_builds() -> anyhow::Result<()> {
    require_go!();
    let sdk = format!("//@heph/go/toolchain/{HERMETIC_GO}:go");
    let dir = hcore::fsutil::tempdir()?;
    write_app(dir.path())?;
    let ws = make_workspace_with_gotool(dir, &sdk)?;
    assert_eq!(run_binary(&ws, BUILD).await?, GREETING);
    let record = probe_record(&ws, &sdk).await?;
    assert_eq!(record, serde_json::json!({"shape": "tree"}));
    Ok(())
}

/// I2 through `heph run`: a toolchain with no output named `go` fails naming
/// the toolchain, the shape it was read as and why, and the fix.
#[tokio::test]
async fn toolchain_without_go_names_the_target() -> anyhow::Result<()> {
    require_go!();
    let dir = hcore::fsutil::tempdir()?;
    write_app(dir.path())?;
    write_build(
        dir.path(),
        "tools",
        r#"target(name = "go", driver = "bash", out = ["bin/notgo"], run = "mkdir -p bin && printf '#!/bin/sh\n' > bin/notgo && chmod +x bin/notgo")
"#,
    )?;
    let ws = make_workspace_with_gotool(dir, TOOLS_GO)?;
    let err = run_err(&ws, BUILD).await?;
    for want in [
        "Go toolchain //tools:go staged no output file named `go`",
        "read as a launcher",
        "it declares no `support_files`",
        "Fix: make exactly one output of //tools:go the `go` executable",
        "bin/notgo",
    ] {
        assert!(err.contains(want), "missing {want:?} in:\n{err}");
    }
    Ok(())
}

/// I2 through `heph run`: a toolchain declaring `support_files` is a tree, so
/// its `go` must be at `<GOROOT>/bin/go`; one at the top fails naming the
/// toolchain, the shape, why, and the fix.
#[tokio::test]
async fn tree_toolchain_with_misplaced_go_names_the_target() -> anyhow::Result<()> {
    require_go!();
    let dir = hcore::fsutil::tempdir()?;
    write_app(dir.path())?;
    write_build(
        dir.path(),
        "tools",
        r#"target(
    name = "go",
    driver = "bash",
    out = ["go"],
    support_files = ["pkg/"],
    run = "mkdir -p pkg/tool/x && touch pkg/tool/x/compile && printf '#!/bin/sh\n' > go && chmod +x go",
)
"#,
    )?;
    let ws = make_workspace_with_gotool(dir, TOOLS_GO)?;
    let err = run_err(&ws, BUILD).await?;
    for want in [
        "Go toolchain //tools:go: its `go` is at",
        "not in a `bin/` directory",
        "read as a tree: it declares `support_files`, so it is read as a GOROOT tree",
        "Fix: drop `support_files` to make it a launcher, or put `go` at `<GOROOT>/bin/go`",
    ] {
        assert!(err.contains(want), "missing {want:?} in:\n{err}");
    }
    Ok(())
}

/// D19, D33: a toolchain shipped as one directory output stops working, and
/// the error is the migration: it names the toolchain and says to declare `go`
/// as the output and the rest of the tree as `support_files`. The engine
/// refuses the tool before any Go driver runs; the migration reaches the user
/// through the hint the toolchain's tool input carries (`TOOL_HINT_ANNOTATION`).
#[tokio::test]
async fn directory_output_toolchain_error_carries_the_migration() -> anyhow::Result<()> {
    require_go!();
    let goroot = host_goroot()?;
    let dir = hcore::fsutil::tempdir()?;
    write_app(dir.path())?;
    let run = [
        "mkdir -p go/bin go/pkg/tool".to_string(),
        format!("printf '#!/bin/sh\\nexec \"{goroot}/bin/go\" \"$@\"\\n' > go/bin/go"),
        "chmod +x go/bin/go".to_string(),
        "touch go/VERSION".to_string(),
    ];
    write_build(
        dir.path(),
        "tools",
        &format!(
            "target(name = \"go\", driver = \"bash\", out = [\"go/\"], run = {})\n",
            star_list(&run)
        ),
    )?;
    let ws = make_workspace_with_gotool(dir, TOOLS_GO)?;
    let err = run_err(&ws, BUILD).await?;
    assert!(err.contains("//tools:go"), "the toolchain is named:\n{err}");
    for want in ["support_files", "`go`"] {
        assert!(
            err.contains(want),
            "the error carries the migration (declare `go` as the output, the rest as \
             `support_files`); missing {want:?} in:\n{err}"
        );
    }
    Ok(())
}

/// D15: the probe runs with `GOTOOLCHAIN=local`, so a `go.mod` above its
/// sandbox with a newer `go` line neither downloads a toolchain nor changes
/// the answer: the launcher's own GOROOT. The control shows that the same
/// `go.mod` does make `go env GOROOT` reach for go1.99 under `auto`.
#[tokio::test]
async fn launcher_probe_ignores_a_newer_go_mod() -> anyhow::Result<()> {
    require_go!();
    let goroot = host_goroot()?;
    let dir = hcore::fsutil::tempdir()?;
    let root = dir.path().canonicalize()?;
    std::fs::write(root.join("go.mod"), "module example.com/tc\n\ngo 1.99\n")?;
    let log = Log::new(&root);
    write_build(
        &root,
        "tools",
        &launcher_target("go", &goroot, Some(("L", &log))),
    )?;

    // The control: under `auto` this go.mod asks for another toolchain.
    let control = std::process::Command::new("go")
        .args(["env", "GOROOT"])
        .current_dir(&root)
        .env_remove("GOROOT")
        .env("GOTOOLCHAIN", "auto")
        .env("GOPROXY", "off")
        .env("GOENV", "off")
        .output()?;
    let control_err = String::from_utf8_lossy(&control.stderr);
    assert!(
        !control.status.success() && control_err.contains("go1.99"),
        "control: the go.mod should make `go env` under auto reach for go1.99: {control:?}"
    );

    let ws = make_workspace_with_gotool(dir, TOOLS_GO)?;
    let record = probe_record(&ws, TOOLS_GO).await?;
    assert_eq!(record["shape"], "launcher", "{record}");
    assert_eq!(record["goroot"], goroot.as_str(), "{record}");

    let probes: Vec<Invocation> = log
        .lines()?
        .into_iter()
        .filter(Invocation::is_probe)
        .collect();
    let [probe] = &probes[..] else {
        anyhow::bail!("expected one probe, got {probes:?}");
    };
    assert_eq!(probe.gotoolchain, "local", "{probe:?}");
    assert_eq!(probe.goroot, "unset", "{probe:?}");
    assert!(
        Path::new(&probe.cwd).starts_with(&root),
        "the premise: the probe ran below the go.mod at {}, in {}",
        root.display(),
        probe.cwd
    );
    Ok(())
}

/// `go.golist` writes the address of each file's producer into
/// `package_addrs.bin`, so its key holds that address, of a source it names
/// and of one that comes through a group, which the target itself does not
/// name: renaming the producer moves the key, though it still writes the same
/// file.
#[tokio::test]
async fn golist_key_holds_the_address_of_a_sources_producer() -> anyhow::Result<()> {
    require_go!();
    let key = async |member: &str, src: &str| -> anyhow::Result<String> {
        let dir = hcore::fsutil::tempdir()?;
        let root = dir.path().canonicalize()?;
        write_build(&root, "tools", &launcher_target("go", "/unused", None))?;
        write_build(
            &root,
            "lib",
            &format!(
                "target(name = {member}, driver = \"bash\", out = \"lib.go\", \
                 run = \"echo package lib > $OUT\")\n\
                 target(name = \"G\", driver = \"group\", deps = [{dep}])\n\
                 target(name = \"list\", driver = \"go.golist\", import_path = \"example.com/lib\", \
                 goos = {goos}, goarch = {goarch}, go_version = {go}, firstparty = True, \
                 deps = {{\"srcfiles\": [{src}]}}, \
                 out = {{\"pkg\": [\"package.bin\"], \"addrs\": [\"package_addrs.bin\"]}})\n",
                src = star(src),
                member = star(member),
                dep = star(&format!(":{member}")),
                goos = star(hcore::htplatform::os()),
                goarch = star(hcore::htplatform::arch()),
                go = star(TOOLS_GO),
            ),
        )?;
        let ws = make_workspace_with_gotool(dir, TOOLS_GO)?;
        hashin(&ws, "//lib:list").await
    };
    let first = key("src", ":G").await?;
    assert_eq!(
        key("src", ":G").await?,
        first,
        "the same workspace, the same key"
    );
    assert_ne!(
        key("renamed", ":G").await?,
        first,
        "the member's address moved"
    );
    assert_ne!(
        key("renamed", ":renamed").await?,
        key("src", ":src").await?,
        "the source's address moved"
    );
    Ok(())
}

/// What a `go.link` of [`link_key`] is made of: the target names of its main
/// package's archive and of `lib/a`'s, the producer each import path links
/// (`lib/a`'s, then `lib/b`'s), and its toolchain.
struct Link {
    main: &'static str,
    a: &'static str,
    deps: [&'static str; 2],
    toolchain: (&'static str, &'static str),
}

const LINK: Link = Link {
    main: "main",
    a: "a",
    deps: ["a", "b"],
    toolchain: ("sdk", "go"),
};

/// The key of a `go.link` of `main` against two archives, in a fresh
/// workspace. A key needs the inputs' content, not the link: no archive here
/// is a real one, and no Go runs.
async fn link_key(link: &Link) -> anyhow::Result<String> {
    let dir = hcore::fsutil::tempdir()?;
    let root = dir.path().canonicalize()?;
    let (sdk_pkg, sdk_name) = link.toolchain;
    write_build(&root, sdk_pkg, &launcher_target(sdk_name, "/unused", None))?;
    // The file and its bytes are the same whatever the target is called.
    let archive = |name: &str, file: &str| {
        format!(
            "target(name = {name}, driver = \"bash\", out = {out}, run = {run})\n",
            name = star(name),
            out = star(&format!("{file}.a")),
            run = star(&format!("echo {file} > $OUT")),
        )
    };
    let [dep_a, dep_b] = link.deps.map(|d| star(&format!(":{d}")));
    write_build(
        &root,
        "lib",
        &format!(
            "{main}{a}{b}target(name = \"link\", driver = \"go.link\", \
             goos = {goos}, goarch = {goarch}, go_version = {go}, \
             main_import_path = \"example.com/app\", \
             import_paths = [\"example.com/lib/a\", \"example.com/lib/b\"], \
             deps = {{\"lib_example_com_app\": [{main_dep}], \
             \"lib_example_com_lib_a\": [{dep_a}], \"lib_example_com_lib_b\": [{dep_b}]}}, \
             out = {{\"\": [\"app\"]}})\n",
            main = archive(link.main, "main"),
            a = archive(link.a, "a"),
            b = archive("b", "b"),
            goos = star(hcore::htplatform::os()),
            goarch = star(hcore::htplatform::arch()),
            go = star(&format!("//{sdk_pkg}:{sdk_name}")),
            main_dep = star(&format!(":{}", link.main)),
        ),
    )?;
    let ws = make_workspace_with_gotool(dir, TOOLS_GO)?;
    hashin(&ws, "//lib:link").await
}

/// A link's key holds which archive each import path is linked from, by the
/// archive's bytes: renaming the target that made one keeps the key, and
/// swapping two archives between their import paths, the same set of bytes,
/// moves it.
#[tokio::test]
async fn link_key_holds_the_archive_of_each_import_path_not_its_address() -> anyhow::Result<()> {
    let base = link_key(&LINK).await?;
    assert_eq!(link_key(&LINK).await?, base, "the same workspace");
    let renamed_lib = Link {
        a: "renamed",
        deps: ["renamed", "b"],
        ..LINK
    };
    assert_eq!(link_key(&renamed_lib).await?, base, "a lib was renamed");
    let renamed_main = Link {
        main: "renamed",
        ..LINK
    };
    assert_eq!(link_key(&renamed_main).await?, base, "main was renamed");
    let swapped = Link {
        deps: ["b", "a"],
        ..LINK
    };
    assert_ne!(link_key(&swapped).await?, base, "two archives were swapped");
    Ok(())
}

/// The run sees where its toolchain is staged (GOROOT, for a tree), which is
/// the package its files are in: their paths are in their hashout. So the key
/// holds the package through the files, and not the target's name.
#[tokio::test]
async fn link_key_holds_the_toolchains_files_and_paths_not_its_name() -> anyhow::Result<()> {
    let base = link_key(&LINK).await?;
    let renamed = Link {
        toolchain: ("sdk", "golang"),
        ..LINK
    };
    assert_eq!(link_key(&renamed).await?, base, "the target was renamed");
    let moved = Link {
        toolchain: ("other", "go"),
        ..LINK
    };
    assert_ne!(link_key(&moved).await?, base, "its files moved");
    Ok(())
}

/// The key and the archive of a `go.compile` of `a.go` and `b.go`, in a fresh
/// workspace: `group` declares `//lib:G` over their producers `:a` and `:b`,
/// `//lib:R` is a `relocate` of `:G`, and `srcs` is the compile's source list.
async fn compiled(group: &str, srcs: &str) -> anyhow::Result<(String, Vec<u8>)> {
    let dir = hcore::fsutil::tempdir()?;
    let root = dir.path().canonicalize()?;
    write_build(
        &root,
        "tools",
        &launcher_target("go", &host_goroot()?, None),
    )?;
    let src = |name: &str| {
        format!(
            "target(name = {n}, driver = \"bash\", out = {file}, run = {run})\n",
            n = star(name),
            file = star(&format!("{name}.go")),
            run = star_list(&[
                "echo package lib > $OUT".to_string(),
                format!("echo 'func F{name}() string {{ return \"{name}\" }}' >> $OUT"),
            ]),
        )
    };
    write_build(
        &root,
        "lib",
        &format!(
            "{a}{b}target(name = \"G\", driver = \"group\", {group})\n\
             target(name = \"R\", driver = \"relocate\", dep = \":G\", include = [\"lib/*.go\"])\n\
             target(name = \"lib\", driver = \"go.compile\", p_flag = \"example.com/lib\", \
             out_file = \"lib.a\", goos = {goos}, goarch = {goarch}, go_version = {go}, \
             toolchain_probe = {probe}, deps = {{\"\": {srcs}}}, out = {{\"\": [\"lib.a\"]}})\n",
            a = src("a"),
            b = src("b"),
            goos = star(hcore::htplatform::os()),
            goarch = star(hcore::htplatform::arch()),
            go = star(TOOLS_GO),
            probe = star(&format!("${{runtime_read:{}}}", probe_addr(TOOLS_GO)?)),
        ),
    )?;
    let ws = make_workspace_with_gotool(dir, TOOLS_GO)?;
    let archive = artifact_bytes(&*ws.run("//lib:lib").await.context("compile //lib:lib")?);
    Ok((hashin(&ws, "//lib:lib").await?, archive))
}

/// The compiler writes a package's functions in the order it is given its
/// files, and the order of the members of a relocated group is not in the
/// consumer's key: the archive must not show it.
#[tokio::test]
async fn compile_ignores_the_order_inside_a_relocated_group() -> anyhow::Result<()> {
    require_go!();
    let ab = compiled("deps = [\":a\", \":b\"]", "[\":R\"]").await?;
    let ba = compiled("deps = [\":b\", \":a\"]", "[\":R\"]").await?;
    assert_eq!(ab.0, ba.0, "the premise: the reorder keeps the key");
    assert!(ab.1 == ba.1, "one key, two archives");
    Ok(())
}

/// The members of a transparent group are one dep's files, which the compile
/// reads by path: reordering them moves neither the key nor the archive.
/// Which dep comes first is the target's own order, and is in the key.
#[tokio::test]
async fn compile_ignores_the_order_of_a_transparent_groups_members() -> anyhow::Result<()> {
    require_go!();
    let ab = compiled("deps = [\":a\", \":b\"]", "[\":G\"]").await?;
    let ba = compiled("deps = [\":b\", \":a\"]", "[\":G\"]").await?;
    assert_eq!(ab.0, ba.0, "the run sees the same, so the key must stay");
    assert!(ab.1 == ba.1, "one key, two archives");

    let group = "deps = [\":a\", \":b\"]";
    let ab = compiled(group, "[\":a\", \":b\"]").await?;
    let ba = compiled(group, "[\":b\", \":a\"]").await?;
    assert_ne!(ab.0, ba.0, "the order of the deps reaches the compiler");
    Ok(())
}

/// Two sources listed one by one, and the same two through a transparent
/// group, fill the same places of the slot. If the driver reads them in
/// different orders, the keys must differ.
#[tokio::test]
async fn compile_of_a_transparent_group_never_shares_a_key_with_another_order() -> anyhow::Result<()>
{
    require_go!();
    let group = "deps = [\":b\", \":a\"]";
    let listed = compiled(group, "[\":b\", \":a\"]").await?;
    let grouped = compiled(group, "[\":G\"]").await?;
    assert!(
        listed.0 != grouped.0 || listed.1 == grouped.1,
        "one key, two archives"
    );
    Ok(())
}

/// A gate reads the reports of its `i`-th `report` dep as of build
/// `report_builds[i]`. Moving a report from one group to the next leaves the
/// flat list of reports, and the def, as they were: the key must still move.
#[tokio::test]
async fn lint_gate_key_holds_which_build_a_report_is_of() -> anyhow::Result<()> {
    require_go!();
    let key = async |one: &str, two: &str| -> anyhow::Result<String> {
        let dir = hcore::fsutil::tempdir()?;
        let root = dir.path().canonicalize()?;
        let report = |name: &str| {
            format!(
                "target(name = \"{name}\", driver = \"bash\", out = \"{name}.json\", \
                 run = \"echo {name} > $OUT\")\n"
            )
        };
        write_build(
            &root,
            "lib",
            &format!(
                "{r1}{r2}{r3}target(name = \"one\", driver = \"group\", deps = [{one}])\n\
                 target(name = \"two\", driver = \"group\", deps = [{two}])\n\
                 target(name = \"gate\", driver = \"go.lint_gate\", \
                 deps = {{\"report\": [\":one\", \":two\"]}}, \
                 report_builds = [\"linux\", \"darwin\"])\n",
                r1 = report("r1"),
                r2 = report("r2"),
                r3 = report("r3"),
            ),
        )?;
        let ws = make_workspace_with_gotool(dir, TOOLS_GO)?;
        hashin(&ws, "//lib:gate").await
    };
    let first = key("\":r1\", \":r2\"", "\":r3\"").await?;
    assert_eq!(
        key("\":r1\", \":r2\"", "\":r3\"").await?,
        first,
        "the same workspace, the same key"
    );
    assert_ne!(
        key("\":r1\"", "\":r2\", \":r3\"").await?,
        first,
        "r2 is now of another build"
    );
    Ok(())
}

/// Two toolchains in one request: two launchers, each `go` in its own package
/// (one local name), naming two GOROOTs. Each consumer runs its own `go` with
/// its own probe's GOROOT, and their cache keys differ.
#[tokio::test]
async fn two_toolchains_in_one_request_resolve_separately() -> anyhow::Result<()> {
    require_go!();
    let host = host_goroot()?;
    let dir = hcore::fsutil::tempdir()?;
    let root = dir.path().canonicalize()?;
    let scratch = tempfile::tempdir()?;
    let other = second_goroot(scratch.path(), &host)?;
    write_app(&root)?;
    let log = Log::new(&root);
    write_build(&root, "a", &launcher_target("go", &host, Some(("A", &log))))?;
    write_build(
        &root,
        "b",
        &launcher_target("go", &other, Some(("B", &log))),
    )?;
    write_build(&root, "lists/a", &golist_target("list", "//a:go")?)?;
    write_build(&root, "lists/b", &golist_target("list", "//b:go")?)?;
    write_build(
        &root,
        "req",
        r#"target(name = "all", driver = "group", deps = ["//lists/a:list", "//lists/b:list"])
"#,
    )?;
    let ws = make_workspace_with_gotool(dir, TOOLS_GO)?;
    ws.run("//req:all")
        .await
        .context("one request, two toolchains")?;

    let lines = log.lines()?;
    for (tag, want) in [("A", &host), ("B", &other)] {
        let lists: Vec<&Invocation> = lines
            .iter()
            .filter(|i| i.tag == tag && i.args.starts_with("list"))
            .collect();
        assert!(!lists.is_empty(), "{tag}'s go never listed: {lines:?}");
        for list in lists {
            assert_eq!(
                &list.goroot, want,
                "{tag}'s consumer ran with GOROOT {list:?}"
            );
        }
        let probes = lines
            .iter()
            .filter(|i| i.tag == tag && i.is_probe())
            .count();
        assert_eq!(probes, 1, "{tag}'s probe ran once: {lines:?}");
    }
    assert_ne!(
        hashin(&ws, "//lists/a:list").await?,
        hashin(&ws, "//lists/b:list").await?,
        "two toolchains, one cache key"
    );
    Ok(())
}

/// D29: one request holding a tree (the pinned SDK), and two target-mode
/// launchers of one local name in different packages naming different
/// GOROOTs. Each consumer reads its own probe: the tree's records `tree`, each
/// launcher's its own GOROOT, and each launcher's consumer runs with that
/// GOROOT.
#[tokio::test]
async fn mixed_toolchains_read_their_own_probe() -> anyhow::Result<()> {
    require_go!();
    let host = host_goroot()?;
    let sdk = format!("//@heph/go/toolchain/{HERMETIC_GO}:go");
    let dir = hcore::fsutil::tempdir()?;
    let root = dir.path().canonicalize()?;
    let scratch = tempfile::tempdir()?;
    let other = second_goroot(scratch.path(), &host)?;
    write_app(&root)?;
    let log = Log::new(&root);
    write_build(&root, "a", &launcher_target("go", &host, Some(("A", &log))))?;
    write_build(
        &root,
        "b",
        &launcher_target("go", &other, Some(("B", &log))),
    )?;
    write_build(&root, "lists/a", &golist_target("list", "//a:go")?)?;
    write_build(&root, "lists/b", &golist_target("list", "//b:go")?)?;
    write_build(&root, "lists/t", &golist_target("list", &sdk)?)?;
    write_build(
        &root,
        "req",
        r#"target(name = "all", driver = "group", deps = ["//lists/a:list", "//lists/b:list", "//lists/t:list"])
"#,
    )?;
    let ws = make_workspace_with_gotool(dir, TOOLS_GO)?;
    ws.run("//req:all")
        .await
        .context("one request, three toolchains")?;

    let lines = log.lines()?;
    for (tag, want) in [("A", &host), ("B", &other)] {
        let lists: Vec<&Invocation> = lines
            .iter()
            .filter(|i| i.tag == tag && i.args.starts_with("list"))
            .collect();
        assert!(!lists.is_empty(), "{tag}'s go never listed: {lines:?}");
        for list in lists {
            assert_eq!(
                &list.goroot, want,
                "{tag}'s consumer read another probe: {list:?}"
            );
        }
    }

    assert_eq!(
        probe_record(&ws, &sdk).await?,
        serde_json::json!({"shape": "tree"})
    );
    for (toolchain, want) in [("//a:go", &host), ("//b:go", &other)] {
        let record = probe_record(&ws, toolchain).await?;
        assert_eq!(record["shape"], "launcher", "{toolchain}: {record}");
        assert_eq!(record["goroot"], want.as_str(), "{toolchain}: {record}");
    }
    // Reading the probes again ran none: each was built once, in the request.
    let probes = log.lines()?.iter().filter(|i| i.is_probe()).count();
    assert_eq!(probes, 2, "one probe per launcher: {:?}", log.lines()?);
    Ok(())
}

/// Set in the child process [`host_goflags_and_goenv_do_not_reach_std_install`]
/// spawns: where it writes the archives `std:install` produced.
const STD_ARCHIVES_OUT: &str = "HEPH_TOOLCHAIN_E2E_STD_ARCHIVES_OUT";

/// Every `.a` archive in `pkg`, each as its path, a newline and its bytes.
/// The group's `list.json` is left out: it holds the sandbox's absolute paths,
/// which differ between two workspaces whatever the environment.
fn archives(pkg: &heph::engine::EResult) -> anyhow::Result<Vec<u8>> {
    use heph::hartifactcontent::WalkEntryKind;
    use std::io::Read as _;
    let mut out = Vec::new();
    for artifact in &pkg.artifacts {
        for entry in artifact.walk().context("walk std:install's pkg")? {
            let entry = entry.context("read a pkg entry")?;
            if entry.path.extension().is_none_or(|e| e != "a") {
                continue;
            }
            if let WalkEntryKind::File { mut data, .. } = entry.kind {
                out.extend_from_slice(entry.path.as_os_str().as_encoded_bytes());
                out.push(b'\n');
                data.read_to_end(&mut out)
                    .with_context(|| format!("read {}", entry.path.display()))?;
            }
        }
    }
    Ok(out)
}

/// D20: a host `GOFLAGS=-tags=purego`, and the same in a `go env -w` file
/// under `HOME`, change no archive `std:install` builds in host mode.
///
/// `purego` swaps assembly for Go in `crypto/internal/fips140/sha256` and
/// others (the control checks it does on this host), so a leak shows as
/// different archives under the same key. The environment is process-wide, so
/// each build runs in a child process of this test binary with the env it
/// needs, and writes its archives where the parent reads them.
#[tokio::test]
async fn host_goflags_and_goenv_do_not_reach_std_install() -> anyhow::Result<()> {
    require_go!();
    if let Some(out) = std::env::var_os(STD_ARCHIVES_OUT) {
        let dir = hcore::fsutil::tempdir()?;
        write_app(dir.path())?;
        let ws = make_workspace(dir)?;
        let install = std_install_addr().format();
        let pkg = ws
            .run_addr_outputs(&install, &["pkg"])
            .await
            .context("std:install")?;
        let bytes = archives(&pkg)?;
        anyhow::ensure!(!bytes.is_empty(), "std:install wrote no archives");
        std::fs::write(&out, bytes)?;
        return Ok(());
    }

    let scratch = tempfile::tempdir()?;
    let home = scratch.path().join("home");
    for config_dir in [".config/go", "Library/Application Support/go"] {
        std::fs::create_dir_all(home.join(config_dir))?;
        std::fs::write(home.join(config_dir).join("env"), "GOFLAGS=-tags=purego\n")?;
    }

    // The control: on this host both spellings do change what std builds.
    let list = |env: &[(&str, &std::ffi::OsStr)]| -> anyhow::Result<String> {
        let mut cmd = std::process::Command::new("go");
        cmd.args([
            "list",
            "-f",
            "{{.GoFiles}}",
            "crypto/internal/fips140/sha256",
        ])
        .env_remove("GOFLAGS")
        .env_remove("GOENV")
        .env_remove("XDG_CONFIG_HOME");
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output()?;
        anyhow::ensure!(out.status.success(), "go list: {out:?}");
        Ok(String::from_utf8(out.stdout)?)
    };
    let plain_files = list(&[])?;
    assert_ne!(
        plain_files,
        list(&[("GOFLAGS", "-tags=purego".as_ref())])?,
        "control: GOFLAGS=-tags=purego changes std's files"
    );
    assert_ne!(
        plain_files,
        list(&[("HOME", home.as_os_str())])?,
        "control: the GOENV file under HOME changes std's files"
    );

    let build = |tag: &str, env: &[(&str, &std::ffi::OsStr)]| -> anyhow::Result<Vec<u8>> {
        let out = scratch.path().join(format!("{tag}.archives"));
        let mut cmd = std::process::Command::new(std::env::current_exe()?);
        cmd.args([
            "--exact",
            "host_goflags_and_goenv_do_not_reach_std_install",
            "--nocapture",
        ])
        .env(STD_ARCHIVES_OUT, &out)
        .env_remove("GOFLAGS")
        .env_remove("GOENV")
        .env_remove("XDG_CONFIG_HOME");
        for (k, v) in env {
            cmd.env(k, v);
        }
        let status = cmd
            .status()
            .with_context(|| format!("spawn the {tag} build"))?;
        anyhow::ensure!(status.success(), "the {tag} build failed: {status}");
        std::fs::read(&out).with_context(|| format!("read the {tag} build's archives"))
    };
    let plain = build("plain", &[])?;
    let tainted = build(
        "tainted",
        &[
            ("GOFLAGS", "-tags=purego".as_ref()),
            ("HOME", home.as_os_str()),
        ],
    )?;
    assert!(
        plain == tainted,
        "a host GOFLAGS / GOENV file changed std:install's archives ({} vs {} bytes)",
        plain.len(),
        tainted.len()
    );
    Ok(())
}
