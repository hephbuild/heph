#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

mod common;

use anyhow::Context as _;
use common::{
    HERMETIC_GO, artifact_bytes, artifact_paths, fixture, make_workspace, make_workspace_hermetic,
    make_workspace_host, require_go,
};
use htestkit::Workspace;

#[tokio::test]
async fn test_simple_lib_build_lib() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("simple_lib")?;
    let ws = make_workspace(dir)?;
    let result = ws.run("//:build_lib@v=host").await?;
    assert!(
        !artifact_paths(&result).is_empty(),
        "build_lib should produce at least one artifact"
    );
    Ok(())
}

/// End-to-end proof of the integrated `go_compile` embed path: the driver reads
/// `_golist`'s package.bin for the `//go:embed` patterns, resolves the embedcfg
/// in-process, stages the embed file, and compiles with `-embedcfg`. A green
/// build means the whole embed-in-compile pipeline works (no separate
/// `go_embed` target).
#[tokio::test]
async fn test_embed_build_lib_compiles_with_embedcfg() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_embed")?;
    let ws = make_workspace(dir)?;
    let result = ws.run("//:build_lib@v=host").await?;
    assert!(
        !artifact_paths(&result).is_empty(),
        "embedding build_lib should compile and produce an archive"
    );
    Ok(())
}

/// Embed a file living in a SUBDIRECTORY (`//go:embed resources/script.sh`).
/// Regression: the non-go `**/*` source glob must stage subdir files into the
/// `_golist` sandbox so `go list` resolves the pattern into `EmbedFiles`; a
/// failure surfaces as `compute embedcfg: //go:embed pattern(s) matched no files`.
#[tokio::test]
async fn test_embed_subdir_build_lib_compiles_with_embedcfg() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_embed_subdir")?;
    let ws = make_workspace(dir)?;
    let result = ws.run("//:build_lib@v=host").await?;
    assert!(
        !artifact_paths(&result).is_empty(),
        "subdir-embedding build_lib should compile and produce an archive"
    );
    Ok(())
}

/// Embed a subdir file from a NON-root package (`//app:build_lib`, embed
/// `resources/script.sh`). Exercises the `{pkg}/**/*` glob for a nested package.
#[tokio::test]
async fn test_embed_nested_pkg_build_lib_compiles_with_embedcfg() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_embed_nested")?;
    let ws = make_workspace(dir)?;
    let result = ws.run("//app:build_lib@v=host").await?;
    assert!(
        !artifact_paths(&result).is_empty(),
        "nested-package subdir-embedding build_lib should compile"
    );
    Ok(())
}

/// Embed a subdir file from a package whose embedding .go file is behind a
/// `//go:build linux` constraint, built for goos=linux. Mirrors infhostd:
/// the pattern reaches EmbedPatterns but the file must still resolve into
/// EmbedFiles for the linux build context.
#[tokio::test]
async fn test_embed_buildtagged_file_compiles_with_embedcfg() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_embed_buildtag")?;
    let ws = make_workspace(dir)?;
    let result = ws.run("//app:build_lib@v=linux_amd64").await?;
    assert!(
        !artifact_paths(&result).is_empty(),
        "build-tagged embedding build_lib should compile for goos=linux"
    );
    Ok(())
}

/// Embed via a `go_embed_src`-labeled `group` target wrapping `glob("resources/*")`
/// (the decoupled embed lane). golist excludes go_embed_src, so go list reports
/// empty EmbedFiles by design and the compile must resolve the pattern from the
/// staged go_embed_src files. Repro for the infhostd failure.
#[tokio::test]
async fn test_embed_group_go_embed_src_compiles() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_embed_group")?;
    let ws = make_workspace(dir)?;
    let result = ws.run("//:build_lib@v=host").await?;
    assert!(
        !artifact_paths(&result).is_empty(),
        "go_embed_src group embedding build_lib should compile"
    );
    Ok(())
}

/// Embed a GENERATED file via the go_embed_src lane: a codegen target produces
/// resources/gen.sh (labelled go_embed_src), embedded by //go:embed. golist
/// excludes go_embed_src, so the file is never on disk for go list — the compile
/// must stage+resolve it through the embed_src lane + selector. The decoupling's
/// real path; closest to the infhostd report.
#[tokio::test]
async fn test_embed_generated_go_embed_src_compiles() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_embed_gen")?;
    let ws = make_workspace(dir)?;
    let result = ws.run("//:build_lib@v=host").await?;
    assert!(
        !artifact_paths(&result).is_empty(),
        "generated go_embed_src embedding build_lib should compile"
    );
    Ok(())
}

/// `build_test_lib` (TestEmbed variant) for a build-tagged on-disk embed,
/// goos=linux. The test compile unions embed+test_embed patterns/files; this
/// exercises the path the infhostd `build_test_lib` failure hit.
#[tokio::test]
async fn test_embed_buildtagged_build_test_lib_compiles() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_embed_buildtag")?;
    let ws = make_workspace(dir)?;
    let result = ws.run("//app:build_test_lib@v=linux_amd64").await?;
    assert!(
        !artifact_paths(&result).is_empty(),
        "build-tagged build_test_lib should compile for goos=linux"
    );
    Ok(())
}

/// The deliberate **hermetic** toolchain build: this is the one build test that
/// stages the pinned Go SDK and compiles std from source (its host-`go`
/// counterpart is `test_with_dep_cmd_build_host_toolchain`). Every other build
/// test uses the host toolchain (`make_workspace`) to keep disk/time down.
#[tokio::test]
async fn test_with_dep_cmd_build() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_dep")?;
    let ws = make_workspace_hermetic(dir)?;
    let result = ws.run("//cmd:build@v=host").await?;
    assert!(
        !artifact_paths(&result).is_empty(),
        "cmd build should produce at least one artifact"
    );
    Ok(())
}

/// A `main` package printing `main.version`, and a `//infra:version` target
/// whose single output is `version`. `stamp` is the `-X` value the link reads.
fn write_stamp_fixture(root: &std::path::Path, version: &str, stamp: &str) -> anyhow::Result<()> {
    std::fs::write(root.join("go.mod"), "module example.com/stamp\n\ngo 1.21\n")?;
    std::fs::create_dir_all(root.join("app"))?;
    std::fs::write(
        root.join("app/main.go"),
        "package main\n\nimport \"fmt\"\n\nvar version string\n\nfunc main() { fmt.Print(version) }\n",
    )?;
    std::fs::write(
        root.join("app/BUILD"),
        format!(
            r#"provider_state(provider = "go", link = {{"flags": ["-X", "main.version={stamp}"]}})"#
        ),
    )?;
    write_version(root, version)
}

/// (Re)write `//infra:version`'s output to `version`.
fn write_version(root: &std::path::Path, version: &str) -> anyhow::Result<()> {
    std::fs::create_dir_all(root.join("infra"))?;
    std::fs::write(
        root.join("infra/BUILD"),
        format!(
            r#"target(name = "version", driver = "bash", out = "version.txt", run = "printf '{version}' > $OUT")"#
        ),
    )?;
    Ok(())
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

/// The linker needs `runtime` whether or not anything imports it: a program
/// with no imports, with `unsafe` alone (which names no archive), or with a
/// package that itself imports nothing, links and runs, and so does the test
/// binary of a package without imports.
#[tokio::test]
async fn a_program_without_imports_links_and_runs() -> anyhow::Result<()> {
    require_go!();
    let dir = hcore::fsutil::tempdir()?;
    let root = dir.path();
    let write = |file: &str, src: &str| -> anyhow::Result<()> {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().context("a file in a package")?)?;
        Ok(std::fs::write(path, src)?)
    };
    write("go.mod", "module example.com/bare\n\ngo 1.21\n")?;
    write("none/main.go", "package main\n\nfunc main() {}\n")?;
    write(
        "unsafeonly/main.go",
        "package main\n\nimport _ \"unsafe\"\n\nfunc main() {}\n",
    )?;
    write(
        "leafonly/main.go",
        "package main\n\nimport _ \"unicode/utf8\"\n\nfunc main() {}\n",
    )?;
    write("lib/lib.go", "package lib\n\nfunc One() int { return 1 }\n")?;
    write(
        "lib/lib_test.go",
        "package lib\n\nimport \"testing\"\n\nfunc TestOne(t *testing.T) {\n\tif One() != 1 {\n\t\tt.Fatal()\n\t}\n}\n",
    )?;
    let ws = make_workspace(dir)?;

    ws.run("//lib:test@v=host").await?;
    let mut failed = Vec::new();
    for pkg in ["none", "unsafeonly", "leafonly"] {
        if let Err(e) = run_binary(&ws, &format!("//{pkg}:build@v=host")).await {
            failed.push(format!("{pkg}: {e:#}"));
        }
    }
    // Race binaries are macOS only; `runtime/race` does not import `runtime`.
    #[cfg(target_os = "macos")]
    if let Err(e) = run_binary(&ws, "//none:build@race=1,v=host").await {
        failed.push(format!("none, race: {e:#}"));
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    Ok(())
}

async fn hashin(ws: &Workspace, addr: &str) -> anyhow::Result<String> {
    Ok(ws
        .engine
        .clone()
        .meta(ws.engine.new_state(), &heph::htaddr::parse_addr(addr)?)
        .await?
        .hashin)
}

/// The same engine's state, rebuilt over the same workspace and cache: the
/// user running heph again after an edit.
fn reopen(ws: Workspace) -> anyhow::Result<Workspace> {
    let dir = ws.dir;
    drop(ws.engine);
    make_workspace(dir)
}

const BUILD: &str = "//app:build@v=host";

/// `-X main.version=${read://…}` stamps the producer's value, and the value
/// is part of the link's key: a new version relinks and stamps the new one.
#[tokio::test]
async fn link_stamps_read_version() -> anyhow::Result<()> {
    require_go!();
    let dir = hcore::fsutil::tempdir()?;
    write_stamp_fixture(dir.path(), "1.0.0", "${read://infra:version}")?;
    let ws = make_workspace(dir)?;
    assert_eq!(run_binary(&ws, BUILD).await?, "1.0.0");
    let before = hashin(&ws, BUILD).await?;

    write_version(ws.dir.path(), "2.0.0")?;
    let ws = reopen(ws)?;
    assert_ne!(
        hashin(&ws, BUILD).await?,
        before,
        "a ${{read:}} value is keyed: a new version is a new link"
    );
    assert_eq!(run_binary(&ws, BUILD).await?, "2.0.0");
    Ok(())
}

/// `-X main.version=${runtime_read://…}` stamps the producer's value without
/// keying the link on it: a new version is a link hit, and the binary keeps
/// the stamp it was linked with.
#[tokio::test]
async fn link_stamps_runtime_read_version_without_relinking() -> anyhow::Result<()> {
    require_go!();
    let dir = hcore::fsutil::tempdir()?;
    write_stamp_fixture(dir.path(), "1.0.0", "${runtime_read://infra:version}")?;
    let ws = make_workspace(dir)?;
    assert_eq!(run_binary(&ws, BUILD).await?, "1.0.0");
    let before = hashin(&ws, BUILD).await?;

    write_version(ws.dir.path(), "2.0.0")?;
    let ws = reopen(ws)?;
    // The control: the producer did change.
    assert_eq!(
        common::artifact_string(&*ws.run("//infra:version").await?),
        "2.0.0"
    );
    assert_eq!(hashin(&ws, BUILD).await?, before);
    assert_eq!(
        run_binary(&ws, BUILD).await?,
        "1.0.0",
        "a link hit keeps the stamp it was linked with"
    );
    Ok(())
}

/// O5: a link's bytes do not depend on where the sandbox is. Two copies of one
/// workspace, each with its own home and so its own sandbox root, link the
/// same binary with the hermetic SDK, whose GOROOT is a path inside the
/// sandbox.
///
/// Under `bash` it did not hold: the linker wrote that absolute GOROOT
/// (`<sandbox>/ws/@heph/go/toolchain/<v>/go`) into the binary as
/// `runtime.defaultGOROOT`, and on macOS the Mach-O UUID and code signature
/// followed from it. The link now runs the linker with `GOROOT=`, as
/// `go build -trimpath` does.
#[tokio::test]
async fn link_is_byte_identical_across_sandbox_roots() -> anyhow::Result<()> {
    require_go!();
    let mut bins = Vec::new();
    for _ in 0..2 {
        let dir = hcore::fsutil::tempdir()?;
        write_stamp_fixture(dir.path(), "1.0.0", "${read://infra:version}")?;
        let ws = make_workspace_hermetic(dir)?;
        bins.push(artifact_bytes(&*ws.run(BUILD).await?));
    }
    assert!(!bins[0].is_empty(), "the link produced a binary");
    assert!(
        bins[0] == bins[1],
        "the same link from two sandbox roots differs ({} vs {} bytes)",
        bins[0].len(),
        bins[1].len()
    );
    Ok(())
}

/// The host toolchain's GOROOT is no more a part of the binary than the
/// sandbox's: neither as `runtime.defaultGOROOT` nor as the expansion of the
/// `$GOROOT/` file names its std was compiled with. Otherwise one link differs
/// between two machines whose Go lives at different paths.
#[tokio::test]
async fn a_host_toolchain_link_carries_no_host_goroot() -> anyhow::Result<()> {
    require_go!();
    let out = std::process::Command::new("go")
        .args(["env", "GOROOT"])
        .output()?;
    let goroot = String::from_utf8(out.stdout)?.trim().to_string();
    anyhow::ensure!(!goroot.is_empty(), "go env GOROOT printed nothing");
    let dir = hcore::fsutil::tempdir()?;
    write_stamp_fixture(dir.path(), "1.0.0", "${read://infra:version}")?;
    let ws = make_workspace_host(dir)?;
    let bin = artifact_bytes(&*ws.run(BUILD).await?);
    assert!(!bin.is_empty(), "the link produced a binary");
    assert!(
        !bin.windows(goroot.len()).any(|w| w == goroot.as_bytes()),
        "the binary carries the host GOROOT {goroot}"
    );
    assert_eq!(run_binary(&ws, BUILD).await?, "1.0.0", "and it runs");
    Ok(())
}

/// The default buildmode (`exe`) must produce a Linux binary with **no**
/// `PT_INTERP` — a static executable that runs in a `FROM scratch` image. heph
/// used to hardcode `-buildmode=pie`, which emits an interpreter even with cgo
/// off and internal linking, so a scratch container failed at `execve`.
///
/// Cross-compiled to linux/amd64 so the assertion holds on every build host; the
/// link itself is the other half of the test, since `exe` mode also drops
/// `-shared` from the compile and a mismatch between the two fails the link.
#[tokio::test]
async fn test_default_buildmode_links_a_static_binary() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_dep")?;
    let ws = make_workspace_hermetic(dir)?;
    let result = ws.run("//cmd:build@v=linux_amd64").await?;
    assert!(
        !common::has_interp(&common::artifact_bytes(&result))?,
        "default (buildmode=exe) must link statically — no PT_INTERP"
    );
    Ok(())
}

/// The `buildmode = "pie"` knob is the escape hatch, and it must still work: the
/// compile side has to put `-shared` back, otherwise the PIE link fails on the
/// asm relocations of transitive deps. The result carries `PT_INTERP` — the very
/// thing `exe` avoids — so the two tests together pin both directions.
#[tokio::test]
async fn test_pie_buildmode_links_a_position_independent_binary() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_dep")?;
    let ws = make_workspace_hermetic(dir)?;
    let result = ws.run("//cmd:build@v=linux_amd64_pie").await?;
    assert!(
        common::has_interp(&common::artifact_bytes(&result))?,
        "buildmode=pie must produce a PIE with an interpreter"
    );
    Ok(())
}

/// Whether a linked binary (ELF or Mach-O) carries DWARF: a `.debug_info`
/// section, under any of the names the formats give it (`__debug_info`,
/// compressed `.zdebug_info`/`__zdebug_info`), which `object` maps for us.
fn has_dwarf(data: &[u8]) -> anyhow::Result<bool> {
    use object::Object as _;
    let file = object::File::parse(data).context("parse the linked binary")?;
    Ok(file.section_by_name(".debug_info").is_some())
}

/// Under a variant that strips its binaries (`ldflags = ["-s", "-w"]`), the
/// debug tree's test binary still carries DWARF: its link appends
/// `-s=false -w=false` after the variant's flags, and the linker's last
/// setting wins. `:test`'s binary stays stripped, which also shows the
/// variant's flags reached the link (the check is not vacuous). Linked for
/// the host, so the same assertion covers an ELF on linux and a Mach-O on
/// darwin.
#[tokio::test]
async fn debug_tree_test_binary_keeps_dwarf_under_a_stripping_variant() -> anyhow::Result<()> {
    require_go!();
    let dir = hcore::fsutil::tempdir()?;
    let root = dir.path();
    std::fs::write(root.join("go.mod"), "module example.com/strip\n\ngo 1.21\n")?;
    std::fs::create_dir_all(root.join("pkg"))?;
    std::fs::write(
        root.join("pkg/lib.go"),
        "package pkg\n\nfunc Add(a, b int) int { return a + b }\n",
    )?;
    std::fs::write(
        root.join("pkg/lib_test.go"),
        "package pkg\n\nimport \"testing\"\n\nfunc TestAdd(t *testing.T) {\n\tif Add(1, 2) != 3 {\n\t\tt.Fatal(\"add\")\n\t}\n}\n",
    )?;
    std::fs::write(
        root.join("pkg/BUILD"),
        format!(
            r#"provider_state(
    provider = "go",
    variants = {{"stripped": {{"goos": "{}", "goarch": "{}", "ldflags": ["-s", "-w"]}}}},
)"#,
            hcore::htplatform::os(),
            hcore::htplatform::arch(),
        ),
    )?;
    let ws = make_workspace(dir)?;

    let plain = artifact_bytes(&*ws.run("//pkg:build_test@v=stripped").await?);
    assert!(
        !has_dwarf(&plain)?,
        "`:test`'s binary should be stripped as the variant says"
    );
    let debug = artifact_bytes(&*ws.run("//pkg:build_test@debug=1,v=stripped").await?);
    assert!(
        has_dwarf(&debug)?,
        "the debug tree's test binary has no DWARF under a stripping variant"
    );
    Ok(())
}

/// std is built with the variant its `vp` declares, and reads that package's
/// BUILD file alone: a broken one elsewhere in the module does not fail it. Spec
/// only, so nothing compiles.
#[tokio::test]
async fn test_std_resolves_beside_a_broken_build_file() -> anyhow::Result<()> {
    require_go!();
    let dir = hcore::fsutil::tempdir()?;
    for (path, content) in [
        ("big/go.mod", "module example.com/big\n\ngo 1.24\n"),
        (
            "big/BUILD",
            "provider_state(provider = \"go\", variants = {\"cross\": {\"goos\": \"linux\", \"goarch\": \"amd64\"}})\n",
        ),
        (
            "big/unrelated/broken/BUILD",
            "fail(\"unrelated package\")\n",
        ),
    ] {
        let file = dir.path().join(path);
        std::fs::create_dir_all(file.parent().expect("parent"))?;
        std::fs::write(file, content)?;
    }
    let ws = make_workspace(dir)?;
    let spec = |addr: &'static str| {
        let engine = std::sync::Arc::clone(&ws.engine);
        async move {
            let rs = engine.new_state();
            engine.get_spec(rs, &heph::htaddr::parse_addr(addr)?).await
        }
    };
    spec("//@heph/go/std/errors:build_lib@v=cross,vp=big").await?;

    // The declaration is still read from `big`: a name it does not declare is
    // the error that says so.
    let err = spec("//@heph/go/std/errors:build_lib@v=nope,vp=big")
        .await
        .err()
        .expect("undeclared");
    assert!(
        format!("{err:#}").contains("`nope` is not declared at package `big`"),
        "{err:#}"
    );

    // So is a `vp` that is no directory at all.
    let err = spec("//@heph/go/std/errors:build_lib@v=cross,vp=big/missing")
        .await
        .err()
        .expect("no such package");
    assert!(
        format!("{err:#}").contains("`cross` is not declared at package `big/missing`"),
        "{err:#}"
    );

    // A `vp` whose own BUILD file is broken fails with that file's error: "not
    // declared" would send the user to the wrong fix.
    let err = spec("//@heph/go/std/errors:build_lib@v=cross,vp=big/unrelated/broken")
        .await
        .err()
        .expect("broken package");
    let text = format!("{err:#}");
    assert!(text.contains("unrelated package"), "{text}");
    assert!(!text.contains("not declared"), "{text}");
    Ok(())
}

/// End-to-end proof of the cross-subtree variant universe: the `release` variant
/// is declared ONLY at `//cmd` (via its BUILD `provider_state`). Building
/// `//cmd:build@v=release` threads `vp=cmd` onto the `//lib` dependency, whose own
/// ancestry does not contain `release` (cmd is a sibling of lib). Resolving it
/// therefore exercises the real engine `states_at` path — `cmd`'s own
/// declaration — not the ancestry fast path. A green build means the whole cross-subtree
/// resolution works through the actual engine, not just a mocked executor.
#[tokio::test]
async fn test_variant_declared_at_sibling_resolves_via_universe() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("variant_sibling")?;
    let ws = make_workspace(dir)?;
    let result = ws.run("//cmd:build@v=release").await?;
    assert!(
        !artifact_paths(&result).is_empty(),
        "a variant declared at a sibling package must resolve for the lib dep and build"
    );
    Ok(())
}

/// End-to-end proof of the `go_compile` **assembly** pipeline (symabis →
/// compile → per-`.s` asm → `pack r`). First-party packages never carry `.s`
/// files in this provider, so asm is only reachable through a thirdparty module:
/// `klauspost/cpuid/v2` ships per-arch assembly. Building its `build_lib` runs
/// the whole asm path. The module download needs the network, so a download
/// failure (offline CI) skips; any *other* failure (i.e. the asm compile itself)
/// fails loudly so a real regression isn't hidden.
#[tokio::test]
async fn test_thirdparty_asm_build_lib_compiles() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("thirdparty_asm")?;
    let ws = make_workspace(dir)?;
    let lib = "//@heph/go/thirdparty/github.com/klauspost/cpuid/v2@v2.2.5:build_lib@v=host";
    match ws.run(lib).await {
        Ok(result) => {
            assert!(
                !artifact_paths(&result).is_empty(),
                "cpuid build_lib (asm) should compile and produce an archive"
            );
        }
        Err(e) => {
            let msg = format!("{e:?}").to_lowercase();
            // Not "download": the failing target's own address contains it, so
            // that word skipped every failure of the download target itself.
            let networky = msg.contains("dial")
                || msg.contains("lookup")
                || msg.contains("connection")
                || msg.contains("proxy")
                || msg.contains("timeout");
            if networky {
                eprintln!("skipping thirdparty asm e2e (module download unavailable): {e:?}");
            } else {
                return Err(e);
            }
        }
    }
    Ok(())
}

/// A module download through the hermetic SDK, with real `go` and a real scratch
/// module cache. Needs the network twice. A failure to get the SDK skips, and a
/// failure of `go mod download` skips only on a network error; any other failure
/// fails.
#[tokio::test]
async fn test_thirdparty_download_with_hermetic_sdk() -> anyhow::Result<()> {
    let dir = fixture("thirdparty_asm")?;
    let ws = make_workspace_hermetic(dir)?;
    let sdk = format!("//@heph/go/toolchain/{HERMETIC_GO}:go");
    if let Err(e) = ws.run(&sdk).await {
        eprintln!("skipping hermetic download e2e (SDK unavailable): {e:?}");
        return Ok(());
    }
    let download = "//@heph/go/thirdparty/github.com/klauspost/cpuid/v2@v2.2.5:download";
    match ws.run(download).await {
        Ok(result) => {
            let paths = artifact_paths(&result);
            for file in ["go.mod", "cpuid.go"] {
                assert!(
                    paths.iter().any(|p| p.ends_with(file)),
                    "download should expose the module's {file}: {paths:?}"
                );
            }
            assert!(!paths.iter().any(|p| p.ends_with("mod.json")), "{paths:?}");
        }
        Err(e) => {
            let msg = format!("{e:?}").to_lowercase();
            let networky = ["dial", "lookup", "connection", "timeout", "tls"]
                .iter()
                .any(|needle| msg.contains(needle));
            if networky {
                eprintln!("skipping hermetic download e2e (network unavailable): {e:?}");
            } else {
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Same build, but with `gotool = "host"`: the provider uses the host `go`
/// (resolved from PATH / `go env GOROOT` in-sandbox) instead of a hermetic SDK.
#[tokio::test]
async fn test_with_dep_cmd_build_host_toolchain() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_dep")?;
    let ws = make_workspace_host(dir)?;
    let result = ws.run("//cmd:build@v=host").await?;
    assert!(
        !artifact_paths(&result).is_empty(),
        "host-toolchain cmd build should produce at least one artifact"
    );
    Ok(())
}

/// Regression: a package mixing a go_src static `//go:embed` (resources/x.sh on
/// disk, no target) with a go_embed_src embed (ui_dist, decoupled out of golist).
/// `go list` resolves embeds atomically, so the unresolved go_embed_src patterns
/// must NOT poison resolution of the co-located static embed.
#[tokio::test]
async fn test_embed_mixed_go_src_and_go_embed_src_compiles() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_embed_mixed")?;
    let ws = make_workspace(dir)?;
    let result = ws.run("//:build_lib@v=host").await?;
    assert!(
        !artifact_paths(&result).is_empty(),
        "mixed go_src + go_embed_src embedding build_lib should compile"
    );
    Ok(())
}

#[tokio::test]
async fn test_embed_mixed_build_testmain_lib() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("with_embed_mixed")?;
    let ws = make_workspace(dir)?;
    let result = ws.run("//:build_testmain_lib@v=host").await?;
    assert!(
        !artifact_paths(&result).is_empty(),
        "testmain_lib should compile"
    );
    Ok(())
}

/// The embedded asset is produced by a codegen target that itself runs a Go tool
/// built in-tree — so the asset's target transitively depends on that package's
/// `_golist`, while `_golist`'s own source set is a *query* over the codegen root.
/// A query candidate that cycles is skipped, and which side of a cycle is detected
/// depends on scheduling — so this must not resolve differently run to run.
///
/// Run twice: the failure this guards ("//go:embed pattern(s) matched no files")
/// is scheduling-dependent, so a single green run proves little.
#[tokio::test]
async fn test_embed_generated_by_in_tree_tool_resolves_deterministically() -> anyhow::Result<()> {
    require_go!();
    // Host go: a hermetic SDK would re-download per attempt.
    for attempt in 0..2 {
        let ws = make_workspace_host(fixture("embed_gen_tool")?)?;
        let result = ws
            .run("//app:build_lib@v=host")
            .await
            .with_context(|| format!("attempt {attempt}"))?;
        assert!(
            !artifact_paths(&result).is_empty(),
            "attempt {attempt}: build_lib must compile"
        );
    }
    Ok(())
}

/// The embedded asset is generated by a target in a **sub**-package of the Go
/// package that embeds it (`app/openapi` generating into `app`'s tree) — the shape
/// a real repo takes when an OpenAPI spec is bundled next to the code embedding it,
/// with the codegen root declared in that sub-package.
///
/// `tree_output(app)` matches it (its output lands under `app/`), but the `go_src`
/// query's *scope* term has to reach it too. Nothing else can: the fs glob skips
/// codegen-stamped files, so if the query misses it, the file reaches `go list`
/// only when the on-disk copy happens to be unstamped — a coin flip, which is how
/// this surfaced in the wild (~1 run in 3 failing with "matched no files").
#[tokio::test]
async fn test_embed_generated_in_subpackage_of_the_embedder() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace_host(fixture("embed_gen_subpkg")?)?;
    let result = ws.run("//app:build_lib@v=host").await?;
    assert!(
        !artifact_paths(&result).is_empty(),
        "build_lib embedding a sub-package's generated asset must compile"
    );
    Ok(())
}

/// D7/D15 end to end: a Go test whose package declares `test = {"resources":
/// {"cpu": 2}, "env": {"N": "${resource:cpu}"}}`, run on a 2-cpu pool, sees
/// `N=2`, and heph leaves `GOMAXPROCS` alone, so the binary still sizes itself
/// from the host. The assertions live in the Go test: the target passes only
/// if both hold, and it prints both so a failure's log tail shows what it saw.
#[tokio::test]
async fn go_test_sees_resource_cpu_and_host_gomaxprocs() -> anyhow::Result<()> {
    require_go!();
    let dir = hcore::fsutil::tempdir()?;
    let root = dir.path();
    std::fs::write(root.join("go.mod"), "module example.com/cpus\n\ngo 1.21\n")?;
    std::fs::create_dir_all(root.join("p"))?;
    std::fs::write(root.join("p/p.go"), "package p\n")?;
    std::fs::write(
        root.join("p/p_test.go"),
        r#"package p

import (
	"os"
	"runtime"
	"testing"
)

func TestAllotment(t *testing.T) {
	t.Logf("N=%s GOMAXPROCS=%d NumCPU=%d", os.Getenv("N"), runtime.GOMAXPROCS(0), runtime.NumCPU())
	if got := os.Getenv("N"); got != "2" {
		t.Fatalf("N = %q, want \"2\"", got)
	}
	if runtime.GOMAXPROCS(0) != runtime.NumCPU() {
		t.Fatalf("GOMAXPROCS = %d, want NumCPU %d: heph must not set it", runtime.GOMAXPROCS(0), runtime.NumCPU())
	}
}
"#,
    )?;
    std::fs::write(
        root.join("p/BUILD"),
        r#"provider_state(provider = "go", test = {"resources": {"cpu": 2}, "env": {"N": "${resource:cpu}"}})"#,
    )?;
    let ws = common::make_workspace_with_parallelism(dir, 2)?;
    ws.run("//p:test@v=host")
        .await
        .context("the Go test checks N and GOMAXPROCS itself")?;
    Ok(())
}

/// An external test package (`package lib_test`) sees what `lib`'s
/// `export_test.go` exports, as under `go test`: the xtest compiles and links
/// against `lib [lib.test]`, `lib` built with its in-package test files,
/// whenever `lib` has some. The internal test binary, built from the same
/// files, still passes.
#[tokio::test]
async fn go_xtest_sees_export_test() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("xtest")?;
    let lib = dir.path().join("lib");
    std::fs::write(
        lib.join("triple.go"),
        "package lib\n\nfunc triple(n int) int { return n * 3 }\n",
    )?;
    std::fs::write(
        lib.join("export_test.go"),
        "package lib\n\n// Triple is triple, for the external tests.\nvar Triple = triple\n",
    )?;
    std::fs::write(
        lib.join("lib_test.go"),
        "package lib\n\nimport \"testing\"\n\n\
         func TestTriple(t *testing.T) {\n\tif triple(2) != 6 {\n\t\tt.Fatal(\"triple(2) != 6\")\n\t}\n}\n",
    )?;
    std::fs::write(
        lib.join("lib_ext_test.go"),
        "package lib_test\n\nimport (\n\t\"testing\"\n\n\t\"example.com/xtest/lib\"\n)\n\n\
         func TestDouble(t *testing.T) {\n\tif lib.Double(2) != 4 {\n\t\tt.Fatal(\"Double(2) != 4\")\n\t}\n}\n\n\
         func TestExportedTriple(t *testing.T) {\n\tif lib.Triple(2) != 6 {\n\t\tt.Fatal(\"Triple(2) != 6\")\n\t}\n}\n",
    )?;
    let ws = make_workspace(dir)?;
    ws.run("//lib:xtest@v=host")
        .await
        .context("the external tests use lib.Triple from export_test.go")?;
    ws.run("//lib:test@v=host")
        .await
        .context("the internal tests")?;
    Ok(())
}

/// An external test package whose package has no in-package test files
/// builds and passes against the plain package.
#[tokio::test]
async fn go_xtest_without_internal_tests() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("xtest")?)?;
    ws.run("//lib:xtest@v=host").await?;
    Ok(())
}

/// #731: a package selection over a Go library builds what the package has.
/// The go provider lists `build` for every variant of `//lib` and declines the
/// ones it will not build; the selection drops those rather than failing on
/// `target not found`, with fail-fast on and off.
#[tokio::test]
async fn package_selection_over_a_library_drops_declined_variants() -> anyhow::Result<()> {
    use futures::TryStreamExt as _;
    use heph::engine::{Discovery, OutputMatcher, ResultOptions};
    use heph::htmatcher::Matcher;
    use heph::htpkg::PkgBuf;

    require_go!();
    // The selection builds `//lib`'s lint targets too, which need the govet
    // built from this tree (see `make_workspace_tree_govet`). Cold: seeding a
    // shared std for this one test would cost more than building it once.
    let ws = common::make_workspace_tree_govet_cold(fixture("with_dep")?)?;
    let lib = Matcher::Package(PkgBuf::from("lib"));

    // Not vacuous: the listing holds a `build` that does not resolve.
    let listed: Vec<heph::htaddr::Addr> = ws
        .engine
        .clone()
        .query(ws.engine.new_state(), &lib, Discovery::Complete)
        .try_collect()
        .await?;
    let existing: Vec<heph::htaddr::Addr> = ws
        .engine
        .clone()
        .query_existing(ws.engine.new_state(), &lib, Discovery::Complete)
        .try_collect()
        .await?;
    assert!(
        listed
            .iter()
            .any(|a| a.name == "build" && !existing.contains(a)),
        "no declined `build` in //lib's listing: {listed:?}"
    );

    for fail_fast in [true, false] {
        let batch = ws
            .engine
            .clone()
            .result(
                ws.engine.new_state_with_events(fail_fast, None),
                &lib,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        assert!(
            batch.errors.is_empty(),
            "fail_fast={fail_fast}: {:?}",
            batch.errors
        );
        assert_eq!(batch.ok.len(), existing.len(), "fail_fast={fail_fast}");
    }
    Ok(())
}
