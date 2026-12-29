// Shared integration-test helper module: each test binary `mod common`s this but
// uses only some helpers, so per-binary dead-code/unused-import warnings are
// expected here (the items are exercised across the suite).
// `allow`, not `expect`: whether an item is dead or an import unused varies per
// test binary, so an `expect` would be unfulfilled in some of them.
#![allow(
    dead_code,
    unused_imports,
    reason = "shared test harness; each test binary uses a different subset"
)]

use anyhow::Context as _;
use heph::engine::PluginParts;
use heph::pluginbuildfile;
use heph::pluginexec;
use heph::pluginhttp;
use heph::pluginstatictarget;
use htestkit::{Workspace, WorkspaceBuilder, copy_dir_to_tempdir};
use plugin_go::plugingo;
use std::path::PathBuf;
// Not `tempfile::TempDir`: a run stages a Go toolchain read-only in the
// workspace, and tempfile's drop cannot remove it.
use hcore::fsutil::TempDir;

pub use htestkit::{artifact_bytes, artifact_paths, artifact_string};

pub mod shared_std;

macro_rules! require_go {
    () => {
        if !crate::common::go_available() {
            crate::common::no_go_or_panic();
            return Ok(());
        }
    };
}
pub(crate) use require_go;

pub fn go_available() -> bool {
    std::process::Command::new("go")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Skipping is fine on a dev machine without Go; in CI it is a broken job.
///
/// Every test in this crate needs `go` on PATH, so a runner without it turns the
/// whole suite green in a quarter of a second — indistinguishable from a suite
/// that passed, and exactly how the macOS leg went untested for as long as it
/// did. Under `CI` this is a hard failure instead.
pub fn no_go_or_panic() {
    assert!(
        std::env::var_os("CI").is_none(),
        "go is not on PATH, so this test would silently skip. In CI that is a \
         broken job, not a skip: the devenv shell provides `pkgs.go` (see \
         devenv.nix), so reaching this means the test is not running inside it."
    );
    eprintln!("skipping: go not in PATH");
}

/// Whether a linked ELF executable declares a `PT_INTERP` program header — i.e.
/// needs a dynamic loader (`/lib/ld-linux-<arch>.so.1`) present at exec time.
///
/// This is the distinction `file(1)` reports as `dynamically linked, interpreter
/// …` vs `statically linked`, and the one that decides whether the binary runs
/// in a `FROM scratch` image. A pure-Go `-buildmode=pie` link has no `DT_NEEDED`
/// entries yet still carries `PT_INTERP`, so "does it link against libc" is the
/// wrong question — this is the right one.
///
/// Mach-O has no equivalent (every darwin executable is dynamically linked
/// against libSystem), so callers gate this on a Linux host.
pub fn has_interp(data: &[u8]) -> anyhow::Result<bool> {
    use object::read::elf::{FileHeader as _, ProgramHeader as _};
    let header =
        object::elf::FileHeader64::<object::Endianness>::parse(data).context("parse as ELF64")?;
    let endian = header.endian().context("ELF endianness")?;
    Ok(header
        .program_headers(endian, data)
        .context("read ELF program headers")?
        .iter()
        .any(|ph| ph.p_type(endian) == object::elf::PT_INTERP))
}

/// `testdata/<name>` of this crate.
///
/// Read from the environment at run time, not with `env!`: CI compiles these
/// tests once into a nextest archive and runs it in other jobs, and nextest
/// sets `CARGO_MANIFEST_DIR` to the crate's directory where the archive is
/// unpacked (`--workspace-remap`). A path baked in at compile time would point
/// at the build job's checkout. `cargo test` sets it too; the compile-time
/// value is only the fallback for a binary run by hand.
pub fn testdata(name: &str) -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from)
        .join("testdata")
        .join(name)
}

pub fn fixture(name: &str) -> anyhow::Result<TempDir> {
    copy_dir_to_tempdir(&testdata(name))
}

/// Builds `addr` in one request; every target's cache outcome in that request,
/// by address.
pub async fn cache_outcomes(
    ws: &Workspace,
    addr: &str,
) -> anyhow::Result<Vec<(String, hcore::events::CacheOutcomeKind)>> {
    use heph::engine::event::BuildEventKind;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
    let parsed = heph::htaddr::parse_addr(addr)?;
    let result = std::sync::Arc::clone(&ws.engine)
        .result_addr(
            std::sync::Arc::clone(&rs),
            &parsed,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await;
    drop(result?);
    let bg = rs.bg_pending();
    drop(rs);
    // Sandbox cleanup: ~10ms alone, but up to 40s when `cargo test` runs a
    // file's rows as threads of one process, each removing cold sandboxes.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while bg.load(std::sync::atomic::Ordering::Acquire) > 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "background work never drained"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let BuildEventKind::CacheOutcome { addr, outcome, .. } = ev.kind {
            out.push((addr, outcome));
        }
    }
    Ok(out)
}

/// Absolute path to the host C compiler, or `None` if there isn't one.
///
/// Only a race build that needs cgo (linux — see `plugingo::factors::cgo_required`)
/// ever resolves the `cc` target this backs; on darwin nothing asks for it.
fn cc_bin_path() -> Option<String> {
    ["cc", "gcc", "clang"]
        .iter()
        .find_map(|name| which::which(name).ok())
        .map(|p| p.to_string_lossy().into_owned())
}

fn go_bin_path() -> String {
    let output = std::process::Command::new("go")
        .args(["env", "GOROOT"])
        .output()
        .expect("go env GOROOT");
    let goroot = String::from_utf8(output.stdout)
        .expect("utf8 goroot")
        .trim()
        .to_string();
    format!("{goroot}/bin/go")
}

/// Pinned hermetic Go toolchain version the e2e suite builds against. Taken from
/// the provider's own constant rather than spelled again: a second copy that
/// drifted would key [`HERMETIC_GO_CHECKSUMS`] to a version nothing downloads,
/// and a checksum entry that misses is not an error — the SDK is then fetched
/// unverified (the driver only warns), so the suite would still pass while
/// testing an unverified toolchain.
pub const HERMETIC_GO: &str = plugingo::DEFAULT_GO_VERSION;
/// `gotool` sentinel selecting the host `go`, from the provider's own constant.
pub const HOST_GO: &str = plugingo::HOST;

/// SDK tarball SHA-256 for [`HERMETIC_GO`] on each `(goos, goarch)` CI builds
/// on. The provider has no built-in table — hermetic builds must supply these
/// via the `checksums` config option — so the suite injects them.
///
/// Only the platform pair is spelled here; the `"<version>/<goos>/<goarch>"`
/// key is rendered by `plugingo::checksum_key` from [`HERMETIC_GO`]
/// (see [`sdk_checksums_for`]), so bumping the version cannot leave a stale key
/// behind that silently matches nothing. Bumping it *does* leave stale hashes —
/// but those fail the download closed, loudly, which is the point.
///
/// Sourced from <https://go.dev/dl/?mode=json>.
const HERMETIC_GO_CHECKSUMS: &[(&str, &str, &str)] = &[
    (
        "linux",
        "amd64",
        "7226736c2339719cda28fbf3a54d71aa63bcefe376e98cef00034268dab24840",
    ),
    (
        "linux",
        "arm64",
        "3392582988a273a87ab5043ee1b2c9c17a2c3c00580bf9326c47a2e0aaaeac92",
    ),
    (
        "darwin",
        "amd64",
        "2b799377704ef12db39bd254995d5c348c9cc8d86562ca817724390e56c38f43",
    ),
    (
        "darwin",
        "arm64",
        "91a44a2b8a716600ad94a4f143e156116620db8828086a6e3602291be9bd0bb4",
    ),
];

/// Checksums to put in the go provider `Config` for a given `gotool`: the
/// hermetic set for a pinned version, empty for `host` (no SDK download).
fn sdk_checksums_for(gotool: &str) -> std::collections::HashMap<String, String> {
    if gotool == HOST_GO {
        return std::collections::HashMap::new();
    }
    HERMETIC_GO_CHECKSUMS
        .iter()
        .map(|(goos, goarch, sha)| {
            (
                plugingo::checksum_key(HERMETIC_GO, goos, goarch),
                sha.to_string(),
            )
        })
        .collect()
}

/// Which Go build variants [`VariantInjector`] declares.
#[derive(Debug, Clone, Copy)]
enum Variants {
    /// `host` only. A gate (`lint-check`) runs once per declared variant, and
    /// each variant compiles its own std, so a lint workspace declares one.
    Host,
    /// `host`, `linux_amd64` and `linux_amd64_pie`.
    All,
    /// `linux_amd64` only, with `ldflags` whose order decides what is linked.
    LinuxAmd64,
}

/// A minimal provider that injects the Go build *variants* every e2e workspace
/// needs, without editing each fixture's BUILD file. Its `probe` returns, for the
/// root package, a `provider="go"` state declaring, of these, the ones its
/// [`Variants`] names:
///   - `host`: the build host's own GOOS/GOARCH (the default the suite uses),
///   - `linux_amd64`: pinned linux/amd64 (for the build-tag cross-compile tests),
///   - `linux_amd64_pie`: as `linux_amd64`, but `buildmode = "pie"`.
///
/// The buildmode tests use the pinned pair rather than `host` so they assert on
/// an ELF whatever the build host is — the distinction they care about
/// (`PT_INTERP` or not) has no Mach-O equivalent.
///
/// Every other endpoint is empty — targets/packages come from the real providers.
struct VariantInjector(Variants);

impl VariantInjector {
    fn variants_state(&self) -> hplugin::provider::State {
        use hcore::htvalue::Value;
        let variant = |goos: &str, goarch: &str| {
            Value::Map(std::collections::HashMap::from([
                ("goos".to_string(), Value::String(goos.to_string())),
                ("goarch".to_string(), Value::String(goarch.to_string())),
            ]))
        };
        let mut variants = std::collections::HashMap::from([(
            "host".to_string(),
            variant(hcore::htplatform::os(), hcore::htplatform::arch()),
        )]);
        match self.0 {
            Variants::Host => {}
            Variants::All => {
                let linux_amd64_pie = Value::Map(std::collections::HashMap::from([
                    ("goos".to_string(), Value::String("linux".to_string())),
                    ("goarch".to_string(), Value::String("amd64".to_string())),
                    ("buildmode".to_string(), Value::String("pie".to_string())),
                ]));
                variants.extend([
                    ("linux_amd64".to_string(), variant("linux", "amd64")),
                    ("linux_amd64_pie".to_string(), linux_amd64_pie),
                ]);
            }
            Variants::LinuxAmd64 => {
                let flags = ["-X=main.who=nobody", "-X=main.who=world"];
                let flags = flags.map(|f| Value::String(f.to_string()));
                variants = std::collections::HashMap::from([(
                    "linux_amd64".to_string(),
                    Value::Map(std::collections::HashMap::from([
                        ("goos".to_string(), Value::String("linux".to_string())),
                        ("goarch".to_string(), Value::String("amd64".to_string())),
                        ("ldflags".to_string(), Value::List(flags.to_vec())),
                    ])),
                )]);
            }
        }
        hplugin::provider::State {
            package: hmodel::htpkg::PkgBuf::from(""),
            provider: "go".to_string(),
            state: std::collections::HashMap::from([(
                "variants".to_string(),
                Value::Map(variants),
            )]),
        }
    }
}

impl hplugin::provider::Provider for VariantInjector {
    fn config(
        &self,
        _req: hplugin::provider::ConfigRequest,
    ) -> anyhow::Result<hplugin::provider::ConfigResponse> {
        Ok(hplugin::provider::ConfigResponse {
            name: "go_variant_injector".to_string(),
        })
    }

    fn list<'a>(
        &'a self,
        _req: hplugin::provider::ListRequest,
        _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> futures::future::BoxFuture<
        'a,
        anyhow::Result<
            Box<dyn Iterator<Item = anyhow::Result<hplugin::provider::ListResponse>> + Send>,
        >,
    > {
        Box::pin(async move { Ok(Box::new(std::iter::empty()) as Box<_>) })
    }

    fn list_packages<'a>(
        &'a self,
        _req: hplugin::provider::ListPackagesRequest,
        _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> futures::future::BoxFuture<
        'a,
        anyhow::Result<
            Box<dyn Iterator<Item = anyhow::Result<hplugin::provider::ListPackageResponse>> + Send>,
        >,
    > {
        Box::pin(async move { Ok(Box::new(std::iter::empty()) as Box<_>) })
    }

    fn get<'a>(
        &'a self,
        _req: hplugin::provider::GetRequest,
        _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> futures::future::BoxFuture<
        'a,
        Result<hplugin::provider::GetResponse, hplugin::provider::GetError>,
    > {
        Box::pin(async move { Err(hplugin::provider::GetError::NotFound) })
    }

    fn probe<'a>(
        &'a self,
        req: hplugin::provider::ProbeRequest,
        _ctoken: &'a (dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> futures::future::BoxFuture<'a, anyhow::Result<hplugin::provider::ProbeResponse>> {
        Box::pin(async move {
            let states = if req.package.as_str().is_empty() {
                vec![self.variants_state()]
            } else {
                vec![]
            };
            Ok(hplugin::provider::ProbeResponse { states })
        })
    }
}

/// Default workspace: builds with the **host** `go` (gotool = "host"). This is
/// what almost every e2e test should use — it reuses the host toolchain's
/// prebuilt std, so it stages no hermetic SDK and builds no std from source,
/// which is dramatically less disk and time. (Staging a full hermetic SDK + std
/// tree per isolated test workspace is what exhausted the CI runner disk.) Only
/// the few tests that specifically exercise the hermetic toolchain use
/// [`make_workspace_hermetic`]. Requires `go` on PATH (guard with `require_go!`).
pub fn make_workspace(dir: TempDir) -> anyhow::Result<Workspace> {
    make_workspace_ordered(dir, false, true, &[], HOST_GO)
}

/// Alias for [`make_workspace`] kept for call sites that spell the host toolchain
/// explicitly.
pub fn make_workspace_host(dir: TempDir) -> anyhow::Result<Workspace> {
    make_workspace(dir)
}

/// [`make_workspace`], linting with heph-govet built from **this tree** rather
/// than the pinned [`GOVET_RELEASE`]. A test of what the lint driver and the
/// tool do together uses this: against the release it tests the driver against
/// a binary that no longer matches it.
///
/// It declares the `host` variant only (see [`Variants::Host`]), and its std
/// comes from the cache lint tests share (see [`shared_std`]). A test that
/// needs no std, or needs its own, uses [`make_workspace_tree_govet_cold`].
pub fn make_workspace_tree_govet(dir: TempDir) -> anyhow::Result<Workspace> {
    let tools = Tools {
        shared_std: true,
        ..Tools::TREE_GOVET
    };
    make_workspace_ordered_runner(dir, false, true, &[], HOST_GO, None, tools)
}

/// [`make_workspace_tree_govet`] sharing nothing: for a test about computing
/// std's facts afresh, and for one that never needs std, which would otherwise
/// wait for the shared cache to be seeded.
pub fn make_workspace_tree_govet_cold(dir: TempDir) -> anyhow::Result<Workspace> {
    make_workspace_ordered_runner(dir, false, true, &[], HOST_GO, None, Tools::TREE_GOVET)
}

/// [`make_workspace_tree_govet`] declaring every variant, for the one gate test
/// that lints a cross-compiled and a pie build: only `host`'s std is shared.
pub fn make_workspace_tree_govet_all_variants(dir: TempDir) -> anyhow::Result<Workspace> {
    let tools = Tools {
        variants: Variants::All,
        shared_std: true,
        ..Tools::TREE_GOVET
    };
    make_workspace_ordered_runner(dir, false, true, &[], HOST_GO, None, tools)
}

/// Build the workspace against the pinned **hermetic** Go SDK ([`HERMETIC_GO`]) —
/// downloaded and staged, with std compiled from source. Expensive (disk + time),
/// so reserve it for the *select few* tests that must prove the hermetic
/// toolchain path itself; everything else uses [`make_workspace`] (host `go`).
pub fn make_workspace_hermetic(dir: TempDir) -> anyhow::Result<Workspace> {
    make_workspace_ordered(dir, false, true, &[], HERMETIC_GO)
}

/// [`make_workspace_hermetic`], with the go plugin behind the plugin interface.
pub fn make_workspace_hermetic_over(dir: TempDir) -> anyhow::Result<Workspace> {
    let tools = Tools {
        seam: plugin_testkit::over,
        ..Tools::RELEASE_GOVET
    };
    make_workspace_ordered_runner(dir, false, true, &[], HERMETIC_GO, None, tools)
}

/// [`make_workspace_hermetic`], linting with the tree's heph-govet (see
/// [`make_workspace_tree_govet`]). As expensive as the hermetic workspace:
/// only for a lint test that must prove the pinned SDK's path.
pub fn make_workspace_hermetic_tree_govet(dir: TempDir) -> anyhow::Result<Workspace> {
    make_workspace_ordered_runner(dir, false, true, &[], HERMETIC_GO, None, Tools::TREE_GOVET)
}

/// A published heph release, the `govet` option of a workspace that never lints:
/// a dev build has no release of its own to point the default at. Nothing in the
/// suite downloads it, since every lint test uses the tree's heph-govet
/// ([`make_workspace_tree_govet`]). This release is built with go1.26, whose
/// `go/types` cannot read the export data of the shell's Go.
pub const GOVET_RELEASE: &str = "v1.0.0-alpha-build.177.721+g21169b25";

/// The `govet` provider option pointing at [`GOVET_RELEASE`]'s download target.
pub fn govet_addr() -> String {
    format!("//@heph/go/govet/{GOVET_RELEASE}:heph-govet")
}

/// Which heph-govet a workspace lints with.
#[derive(Debug, Clone, Copy)]
enum Govet {
    /// [`GOVET_RELEASE`], downloaded through `http_fetch` if anything lints. For
    /// workspaces that don't: it is frozen, so a lint driver tested against it is
    /// not tested against the tool it ships with.
    Release,
    /// `tools/heph-govet` built from this tree (see [`tree_govet_bin`]).
    Tree,
}

/// Static target that stages the tree-built heph-govet. It carries the host
/// `goos`/`goarch` args because the provider adds them to a `govet` addr that has
/// none (the release download templates its URL over them), and an addr with args
/// is used as is.
fn tree_govet_addr() -> String {
    format!(
        "//@heph/bin:heph-govet@goarch={},goos={}",
        hcore::htplatform::arch(),
        hcore::htplatform::os()
    )
}

/// Names a `tools/heph-govet` already built from this tree, for the suite to
/// use instead of building one. CI's `go_e2e_build` job builds it once, with
/// the same command as [`build_tree_govet`], and every `go_e2e` shard sets
/// this: heph-govet links golangci-lint (~220 modules), and a cold build of it
/// in each test process that lints, several at once on one runner, cost a
/// shard minutes.
const TREE_GOVET_ENV: &str = "HEPH_E2E_TREE_GOVET";

/// `tools/heph-govet` built from this tree, once per test process, or the
/// prebuilt one [`TREE_GOVET_ENV`] names.
fn tree_govet_bin() -> anyhow::Result<&'static str> {
    static BIN: std::sync::OnceLock<Result<String, String>> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let bin = match std::env::var_os(TREE_GOVET_ENV) {
            Some(path) => prebuilt_tree_govet(PathBuf::from(path)),
            None => build_tree_govet(),
        };
        bin.map_err(|e| format!("{e:#}"))
    })
    .as_deref()
    .map_err(|e| anyhow::anyhow!("{e}"))
}

/// The heph-govet [`TREE_GOVET_ENV`] names. A missing file is an error, not a
/// fallback build: the variable is set to skip that build.
fn prebuilt_tree_govet(path: PathBuf) -> anyhow::Result<String> {
    anyhow::ensure!(
        path.is_file(),
        "{TREE_GOVET_ENV}={} is not a file",
        path.display()
    );
    path.into_os_string()
        .into_string()
        .map_err(|p| anyhow::anyhow!("{TREE_GOVET_ENV}={} is not UTF-8", p.display()))
}

/// `CARGO_TARGET_TMPDIR`, created: a directory every test process of this
/// checkout shares.
fn target_tmpdir() -> anyhow::Result<PathBuf> {
    // Runtime first, as `testdata` does.
    let dir = std::env::var_os("CARGO_TARGET_TMPDIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    Ok(dir)
}

/// Waits for the lock on the file at `path`, held until the file drops.
fn lock_file(path: &std::path::Path) -> anyhow::Result<std::fs::File> {
    let lock = std::fs::File::create(path).with_context(|| format!("create {}", path.display()))?;
    lock.lock()
        .with_context(|| format!("lock {}", path.display()))?;
    Ok(lock)
}

/// Builds `tools/heph-govet` into the shared `CARGO_TARGET_TMPDIR`.
///
/// Test processes running at once (nextest runs one per test) take a lock
/// around the build, so on a cold Go build cache one of them compiles
/// golangci-lint and the others find it cached, rather than all compiling it
/// side by side. Each renames its binary into place, so a reader never sees a
/// partial one. Always rebuilt rather than reused: a binary left by another
/// tree would be the stale tool this exists to avoid, and with the cache warm
/// the rebuild is a link step.
///
/// CI's `go_e2e_build` job runs the same `go build` (see [`TREE_GOVET_ENV`]).
fn build_tree_govet() -> anyhow::Result<String> {
    // Runtime first, as `testdata` does: CI runs this suite from a nextest archive
    // on another runner, where `--workspace-remap` sets the env var.
    let src = std::env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from)
        .join("../../tools/heph-govet");
    let dir = target_tmpdir()?;
    // Released when it drops, at the end of this function.
    let _lock = lock_file(&dir.join("heph-govet.lock"))?;
    let tmp = dir.join(format!("heph-govet.{}", std::process::id()));
    let out = std::process::Command::new("go")
        .args(["build", "-trimpath", "-o"])
        .arg(&tmp)
        .arg(".")
        .current_dir(&src)
        .env("CGO_ENABLED", "0")
        .output()
        .with_context(|| format!("run go build in {}", src.display()))?;
    anyhow::ensure!(
        out.status.success(),
        "go build of {} failed ({}):\n{}",
        src.display(),
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let bin = dir.join("heph-govet");
    std::fs::rename(&tmp, &bin)
        .with_context(|| format!("move {} to {}", tmp.display(), bin.display()))?;
    Ok(bin.to_string_lossy().into_owned())
}

/// Host toolchain (`gotool = "host"`), with every Go tool defaulting to the
/// exec runner at `runner`. See [`make_workspace_ordered_runner`].
pub fn make_workspace_host_under_runner(dir: TempDir, runner: &str) -> anyhow::Result<Workspace> {
    make_workspace_ordered_runner(
        dir,
        true,
        true,
        &[],
        HOST_GO,
        Some(runner),
        Tools::RELEASE_GOVET,
    )
}

/// [`make_workspace_host_under_runner`], linting with the tree's heph-govet
/// (see [`make_workspace_tree_govet`]).
pub fn make_workspace_tree_govet_under_runner(
    dir: TempDir,
    runner: &str,
) -> anyhow::Result<Workspace> {
    make_workspace_ordered_runner(
        dir,
        true,
        true,
        &[],
        HOST_GO,
        Some(runner),
        Tools::TREE_GOVET,
    )
}

/// Like [`make_workspace`] but with `fs.skip` entries, mirroring a config file's
/// `fs: { skip: [...] }`.
pub fn make_workspace_fs_skip(dir: TempDir, skip: &[&str]) -> anyhow::Result<Workspace> {
    make_workspace_ordered(dir, false, true, skip, HOST_GO)
}

/// [`make_workspace_fs_skip`], linting with the tree's heph-govet (see
/// [`make_workspace_tree_govet`]).
pub fn make_workspace_fs_skip_tree_govet(dir: TempDir, skip: &[&str]) -> anyhow::Result<Workspace> {
    let tools = Tools {
        shared_std: true,
        ..Tools::TREE_GOVET
    };
    make_workspace_ordered_runner(dir, false, true, skip, HOST_GO, None, tools)
}

/// Same as [`make_workspace`] but registers the **go provider before** the
/// buildfile provider. Provider order = registration order, so with go first a
/// `get_spec` for a buildfile target in a Go package dir asks the go provider
/// first — exercising the engine's cycle-containment path.
///
/// `foreign_name_guard` toggles the go provider's
/// [`plugingo::Config::foreign_name_guard`]: pass `false` to let the go provider
/// over-claim foreign names (so the engine's cycle containment is what's tested).
pub fn make_workspace_go_first(
    dir: TempDir,
    foreign_name_guard: bool,
) -> anyhow::Result<Workspace> {
    make_workspace_ordered(dir, true, foreign_name_guard, &[], HOST_GO)
}

fn make_workspace_ordered(
    dir: TempDir,
    go_first: bool,
    foreign_name_guard: bool,
    fs_skip: &[&str],
    gotool: &str,
) -> anyhow::Result<Workspace> {
    make_workspace_ordered_runner(
        dir,
        go_first,
        foreign_name_guard,
        fs_skip,
        gotool,
        None,
        Tools::RELEASE_GOVET,
    )
}

/// A workspace whose Go **tool** drivers default to `runner` — the plugin's
/// `runner:` config-yaml option, which is the only way a generated Go target
/// ever names one. `None` is the plain host, as every other fixture uses.
///
/// Registers the `devenv.runner` driver too, so a fixture can declare the
/// runner target it points at.
fn make_workspace_ordered_runner(
    dir: TempDir,
    go_first: bool,
    foreign_name_guard: bool,
    fs_skip: &[&str],
    gotool: &str,
    runner: Option<&str>,
    tools: Tools,
) -> anyhow::Result<Workspace> {
    workspace_builder(
        dir,
        go_first,
        foreign_name_guard,
        fs_skip,
        gotool,
        runner,
        tools,
    )?
    .build()
    .context("build plugingo workspace")
}

/// What a workspace's go plugin is configured with, besides the toolchain and
/// the runner.
#[derive(Debug, Clone, Copy)]
struct Tools {
    /// Which heph-govet lints.
    govet: Govet,
    /// Whether the go plugin's `dlv` option is set, to [`HOST_DLV`]. Unset
    /// otherwise.
    dlv: bool,
    /// The variants every package builds for.
    variants: Variants,
    /// Whether std comes from the cache lint tests share ([`shared_std`]).
    shared_std: bool,
    /// How the workspace reaches the go plugin.
    seam: Seam,
}

impl Tools {
    /// For a workspace that does not lint.
    const RELEASE_GOVET: Self = Self {
        govet: Govet::Release,
        dlv: false,
        variants: Variants::All,
        shared_std: false,
        seam: linked,
    };
    /// For a workspace that lints, with an empty cache.
    const TREE_GOVET: Self = Self {
        govet: Govet::Tree,
        dlv: false,
        variants: Variants::Host,
        shared_std: false,
        seam: linked,
    };
}

/// What stands between heph and the go plugin: from what the plugin is made of
/// to what the engine registers. [`linked`], or `plugin_testkit::over`, as a
/// loaded library has it. `HEPH_GO_OVER=1` puts every workspace of this crate
/// over the latter: a test that is red with it and green without it shows a
/// value that the plugin interface refuses or changes.
pub type Seam = fn(&heph::engine::PluginInit, PluginParts) -> anyhow::Result<PluginParts>;

/// The plugin as it is, with no interface in between.
pub fn linked(_init: &heph::engine::PluginInit, parts: PluginParts) -> anyhow::Result<PluginParts> {
    Ok(parts)
}

/// The one variant of a [`make_workspace_over`] workspace.
pub const SEAM_VARIANT: &str = "linux_amd64";

/// A workspace that builds for linux/amd64 whatever this machine is, lints with
/// the tree's heph-govet, and reaches the go plugin over `seam`. `caches` are
/// its remote caches.
pub fn make_workspace_over(
    seam: Seam,
    dir: TempDir,
    caches: Vec<heph::engine::RemoteCacheDef>,
) -> anyhow::Result<Workspace> {
    let tools = Tools {
        variants: Variants::LinuxAmd64,
        seam,
        ..Tools::TREE_GOVET
    };
    workspace_builder(dir, false, true, &[], HOST_GO, None, tools)?
        .with_remote_caches(caches)
        .build()
        .context("build plugingo workspace")
}

/// The delve a debug workspace runs: as a real workspace would name the host's
/// (`hostbin`), a shim that execs the `dlv` on `PATH`, which devenv provides.
pub const HOST_DLV: &str = "//@heph/bin:dlv";

/// Absolute path to the host's `dlv`. Missing is an error, not a skip: a debug
/// test that skipped would pass without debugging anything.
fn dlv_bin_path() -> anyhow::Result<String> {
    let path = which::which("dlv")
        .context("no `dlv` on PATH: the devenv shell provides delve (`pkgs.delve`)")?;
    path.to_str()
        .map(str::to_owned)
        .context("the path to `dlv` is not UTF-8")
}

/// [`make_workspace`], with the go plugin's `dlv` option set to [`HOST_DLV`],
/// as a workspace that debugs its tests configures it.
pub fn make_workspace_with_dlv(dir: TempDir) -> anyhow::Result<Workspace> {
    let tools = Tools {
        dlv: true,
        ..Tools::RELEASE_GOVET
    };
    workspace_builder(dir, false, true, &[], HOST_GO, None, tools)?
        .build()
        .context("build plugingo workspace")
}

/// [`make_workspace`] on an engine `parallelism` wide, which is also its `cpu`
/// pool's capacity — what `-j <parallelism>` gives a run.
pub fn make_workspace_with_parallelism(
    dir: TempDir,
    parallelism: usize,
) -> anyhow::Result<Workspace> {
    workspace_builder(dir, false, true, &[], HOST_GO, None, Tools::RELEASE_GOVET)?
        .with_parallelism(parallelism)
        .build()
        .context("build plugingo workspace")
}

/// The builder behind [`make_workspace_ordered_runner`], before `build`.
fn workspace_builder(
    dir: TempDir,
    go_first: bool,
    foreign_name_guard: bool,
    fs_skip: &[&str],
    gotool: &str,
    runner: Option<&str>,
    tools: Tools,
) -> anyhow::Result<WorkspaceBuilder> {
    let Tools {
        govet,
        dlv,
        variants,
        shared_std,
        seam,
    } = tools;
    let seam: Seam = match std::env::var_os("HEPH_GO_OVER") {
        Some(_) => plugin_testkit::over,
        None => seam,
    };
    let dlv_bin = dlv.then(dlv_bin_path).transpose()?;
    let dlv = dlv.then(|| HOST_DLV.to_string());
    // Built here, not by a target: the sandbox has no HOME, so no GOCACHE, and a
    // cold `go build` there would recompile x/tools for every test.
    let tree_govet = match govet {
        Govet::Release => None,
        Govet::Tree => Some(tree_govet_bin()?),
    };
    let govet_opt = match govet {
        Govet::Release => govet_addr(),
        Govet::Tree => tree_govet_addr(),
    };
    let runner = runner.map(str::to_string);
    let provider_runner = runner.clone();
    let gotool = gotool.to_string();
    let go_bin = go_bin_path();
    let cc_bin = cc_bin_path();
    // `fs` is auto-registered by `Engine::new`.
    let mut b = WorkspaceBuilder::from_dir(dir).with_fs_skip(fs_skip.iter().copied());
    if shared_std {
        b = b.with_remote_caches(vec![shared_std::read_only()?]);
    }

    // Inject the Go build variants every fixture builds against, so targets
    // resolve `@v=…` without each BUILD declaring them.
    b = b.with_provider(move |_| Box::new(VariantInjector(variants)));

    // The `go` plugin: its provider and its nine drivers, named `go` and
    // `go.<local>` exactly as the cdylib's are.
    let r = runner.clone();
    let go_plugin = move |init: &heph::engine::PluginInit| -> anyhow::Result<PluginParts> {
        // What heph sends a loaded plugin.
        let mut walks = plugingo::WalkIgnore::default();
        walks.dirs = init.skip_dirs.clone();
        walks.dir_prefixes = vec![".heph".to_owned()];
        walks.globs = init.skip_globs.clone();
        let provider = plugingo::Provider::with_config(
            init.root.to_path_buf(),
            plugingo::Config {
                foreign_name_guard,
                sdk_checksums: sdk_checksums_for(&gotool),
                go_version: gotool,
                govet: govet_opt,
                // The bash half of the runner: the std install and the
                // thirdparty download invoke `go` too, and a build whose
                // compile drivers moved into the environment while these
                // stayed on the host fails on mismatched object versions.
                runner: provider_runner,
                dlv,
                ..Default::default()
            }
            .with_skip(&walks, &[])?,
            init.runtime.clone(),
        )
        .context("plugingo provider")?;
        let parts = PluginParts::default()
            // `heph.go.*`, exported beside the provider as the cdylib does.
            .with_functions(provider.functions())
            .with_provider(Box::new(provider));
        // The drivers are the list the cdylib exports, not a copy of it.
        let parts = plugingo::managed_drivers(r.clone())
            .into_iter()
            .fold(parts, PluginParts::with_managed_driver);
        seam(init, parts)
    };
    let mut go_plugin = Some(go_plugin);

    if go_first && let Some(go) = go_plugin.take() {
        b = b.with_plugin("go", go);
    }

    b = b
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                std::sync::Arc::clone(&init.functions),
            ))
        })
        .with_provider(move |_| {
            let mut targets = vec![pluginstatictarget::Target {
                addr: "//@heph/bin:go".to_string(),
                driver: "bash".to_string(),
                run: Some(format!("cp -p \"{go_bin}\" go")),
                out: std::collections::HashMap::from([(String::new(), vec!["go".to_string()])]),
                codegen: None,
                deps: Default::default(),
                labels: vec![],
                ..Default::default()
            }];
            // Stand-in for the hostbin `//@heph/bin:cc` a real workspace uses,
            // which a race build stages where race needs cgo. A *shim* rather
            // than a copy of the binary: gcc locates its own subprograms
            // relative to argv[0], so a copied driver can't find `cc1`.
            if let Some(cc_bin) = &cc_bin {
                targets.push(pluginstatictarget::Target {
                    addr: "//@heph/bin:cc".to_string(),
                    driver: "bash".to_string(),
                    run: Some(format!(
                        "printf '#!/bin/sh\\nexec \"{cc_bin}\" \"$@\"\\n' > cc\nchmod +x cc"
                    )),
                    out: std::collections::HashMap::from([(String::new(), vec!["cc".to_string()])]),
                    codegen: None,
                    deps: Default::default(),
                    labels: vec![],
                    ..Default::default()
                });
            }
            // Stand-in for the hostbin `//@heph/bin:dlv` ([`HOST_DLV`]), a
            // shim as hostbin's is.
            if let Some(dlv_bin) = &dlv_bin {
                targets.push(pluginstatictarget::Target {
                    addr: HOST_DLV.to_string(),
                    driver: "bash".to_string(),
                    run: Some(format!(
                        "printf '#!/bin/sh\\nexec \"{dlv_bin}\" \"$@\"\\n' > dlv\nchmod +x dlv"
                    )),
                    out: std::collections::HashMap::from([(
                        String::new(),
                        vec!["dlv".to_string()],
                    )]),
                    codegen: None,
                    deps: Default::default(),
                    labels: vec![],
                    ..Default::default()
                });
            }
            if let Some(bin) = tree_govet {
                targets.push(pluginstatictarget::Target {
                    addr: tree_govet_addr(),
                    driver: "bash".to_string(),
                    run: Some(format!("cp -p \"{bin}\" heph-govet")),
                    out: std::collections::HashMap::from([(
                        String::new(),
                        vec!["heph-govet".to_string()],
                    )]),
                    codegen: None,
                    deps: Default::default(),
                    labels: vec![],
                    ..Default::default()
                });
            }
            Box::new(pluginstatictarget::Provider::new(targets).expect("static provider"))
        });

    if let Some(go) = go_plugin.take() {
        b = b.with_plugin("go", go);
    }

    Ok(
        b.with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
            .with_managed_driver(Box::new(pluginexec::Driver::new_exec().with_host_path()))
            .with_plugin("devenv", move |init| {
                let driver = hplugin_devenv::plugindevenv::Driver::new(&init.home);
                let parts = PluginParts::default().with_managed_driver(Box::new(driver));
                seam(init, parts)
            })
            .with_managed_driver(Box::new(pluginhttp::Driver)),
    )
}

/// [`make_workspace`] with the go plugin's `gotool` set to `gotool`: a pinned
/// version, `host`, or a target address (`//tools:go`), as a workspace that
/// brings its own toolchain configures it.
pub fn make_workspace_with_gotool(dir: TempDir, gotool: &str) -> anyhow::Result<Workspace> {
    make_workspace_ordered(dir, false, true, &[], gotool)
}
