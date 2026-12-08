//! Hermetic Go toolchain provisioning.
//!
//! The toolchain is chosen by the required `gotool` provider option. With a
//! pinned version (e.g. `gotool = "1.27.0"`) the provider is fully hermetic: it
//! synthesizes a `//@heph/go/toolchain/<version>:go` target that downloads that
//! Go SDK tarball for the host platform from `go.dev/dl`, verifies its SHA-256,
//! and extracts the SDK tree as a cacheable directory output; every
//! build/list/test target deps that SDK and points `GOROOT` at the staged tree
//! (see [`addr_util::go_sdk_dep`] / [`addr_util::go_run_prelude`]) — reading no
//! `go`/`GOROOT`/`go env` from the host.
//!
//! With `gotool = "host"` ([`HOST`]) the provider instead uses the host `go`
//! (resolved from `PATH` / `go env GOROOT` inside the sandbox): no SDK target,
//! no `gosdk` dep, host env passed through. Non-hermetic by construction.
//!
//! With `gotool = "//pkg:go"` ([`is_target_ref`]) the toolchain comes from
//! another *target* — e.g. `//@heph/bin:go` (host `go` exposed by the hostbin
//! provider) or a `//some/pkg:go` built by the nix driver. The build deps that
//! target in the `gosdk` group exactly like the hermetic SDK, but its staged
//! path is not known ahead of time, so `go`/`GOROOT` are resolved from the
//! staged output at runtime (auto-detecting a GOROOT directory vs. a bare `go`
//! binary; see [`addr_util::go_goroot_prelude`] and the golist driver). How
//! hermetic the result is then depends entirely on what that target produces.
//!
//! The SDK is one cacheable output (the full tree: `go` + `pkg/tool` + `lib` +
//! `src` + version/env metadata; `api/test/doc/misc` excluded — nothing reads
//! them). Consumers don't copy it: it is staged read-only once and exposed to
//! each sandbox via a directory symlink (`hdriver_support::stage`, opted in via
//! [`addr_util::go_sdk_read_only_config`]), so its size is irrelevant per
//! consumer — there is nothing to gain from a trimmed per-consumer subset.
//!
//! This is the in-Rust analogue of how the `v1` Go plugin builds the standard
//! library from source in-sandbox — except here the toolchain itself is also
//! hermetic, so the build depends on nothing host-installed.

use crate::plugingo::factors::{current_goarch, current_goos};
use anyhow::Context;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hdriver_support::driver_managed::{
    ManagedDriver, ManagedRunInput, ManagedRunRequest, ManagedRunResponse,
};
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path};
use hplugin::driver::targetdef::{CacheConfig, Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse,
};
use hplugin::htspec::Spec;
use hplugin::provider::TargetSpec;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// A convenient pinned Go release for tests and as a documented example. The
/// provider requires the toolchain to be chosen explicitly (`gotool` option),
/// so this is not an implicit default for real builds — only a constant the
/// test helpers and examples reference. A hermetic version's tarball SHA-256 may
/// be supplied via the provider's optional `checksums` config option (see
/// [`checksum_key`]) to enforce verification; there is no built-in checksum
/// table, and an absent entry downloads unverified.
///
/// Kept equal to the devenv shell's Go and to `tools/heph-govet/go.mod`: Go
/// 1.27.2 changed the export data format, so heph-govet must be built with a Go
/// at least as new as the one that compiled the archives it reads.
pub const DEFAULT_GO_VERSION: &str = "1.27.4";

/// Frozen Go version the def-hash **golden** tests build their canonical defs
/// from. Deliberately *not* [`DEFAULT_GO_VERSION`]: those goldens exist to catch
/// an accidental change to the def-hash *format*, and the toolchain version is a
/// legitimate hash input, so tracking the default would move every golden on
/// every Go bump — training the reader to re-stamp the constant and dissolving
/// the guard. Bumping the pinned toolchain must not touch a golden; this never
/// changes.
#[cfg(test)]
pub(crate) const HASH_GOLDEN_GO_VERSION: &str = "1.26.4";

/// Sentinel toolchain spec selecting the **host** `go` (read from `PATH` /
/// `go env GOROOT` inside the sandbox) instead of a hermetic pinned SDK. Chosen
/// via `gotool = "host"`. Any other `gotool` value is taken as a pinned hermetic
/// version. Threaded as the `go_version` string everywhere a toolchain is wired;
/// branch on it with [`is_host`].
pub const HOST: &str = "host";

/// Whether `spec` selects the host toolchain (vs. a hermetic pinned version).
pub fn is_host(spec: &str) -> bool {
    spec == HOST
}

/// Whether `spec` selects a **target** toolchain: an explicit target address
/// providing the `go` toolchain, distinguished by a leading `//`. Examples:
/// `//@heph/bin:go` (host `go` exposed by the hostbin provider) or
/// `//some/pkg:go` (a `go` built by the nix driver). The build deps that target
/// in the `gosdk` group, stages its single output, and resolves `go`/`GOROOT`
/// from it at runtime — auto-detecting a full GOROOT tree (a directory whose
/// `bin/go` is used) vs. a bare `go` binary (a file), with `GOROOT` taken from
/// whatever that `go` reports.
pub fn is_target_ref(spec: &str) -> bool {
    spec.starts_with("//")
}

/// The three ways the required `gotool` provider option selects the toolchain.
/// Threaded everywhere as the `go_version` string; classify with [`classify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toolchain<'a> {
    /// `gotool = "host"` — host `go` resolved from `PATH` / `go env GOROOT`.
    Host,
    /// `gotool = "//pkg:go"` — a target producing the toolchain (hostbin, nix, …).
    Target(&'a str),
    /// `gotool = "1.27.0"` — a pinned hermetic SDK downloaded from go.dev.
    Hermetic(&'a str),
}

/// Classify a `gotool` value into the toolchain it selects. `"host"` →
/// [`Toolchain::Host`]; anything starting with `//` → [`Toolchain::Target`];
/// everything else is taken as a pinned hermetic version.
pub fn classify(spec: &str) -> Toolchain<'_> {
    if is_host(spec) {
        Toolchain::Host
    } else if is_target_ref(spec) {
        Toolchain::Target(spec)
    } else {
        Toolchain::Hermetic(spec)
    }
}

/// Base provider package for the hermetic toolchain. The concrete target lives
/// at `{TOOLCHAIN_PKG_PREFIX}/<version>` (e.g. `@heph/go/toolchain/1.27.0`).
pub const TOOLCHAIN_PKG_PREFIX: &str = "@heph/go/toolchain";
pub const TOOLCHAIN_NAME: &str = "go";

/// Driver name registered for the toolchain download.
pub const TOOLCHAIN_DRIVER: &str = "go.toolchain";

/// Directory (relative to the toolchain target's package) the SDK extracts to.
/// The official tarball unpacks a top-level `go/`, so the SDK root — and thus
/// `GOROOT` for every consumer — is `$WORKSPACE_ROOT/{pkg}/go`.
pub const SDK_DIR: &str = "go";

/// The SDK's tools (D7): the files a consumer runs, the toolchain target's
/// outputs. Exactly one is named `go` (I2); `gofmt` stays for users who reach
/// the SDK as a tool. Relative to the toolchain package.
const TOOLCHAIN_TOOLS: [&str; 2] = ["bin/go", "bin/gofmt"];

/// The rest of the GOROOT tree, declared as `support_files` (D2, D7), which is
/// what makes the SDK a tree (I1): the compiler and linker (`pkg/tool`), `lib/`,
/// the std sources (`src/`, needed by `go list` and std-from-source), and the
/// version/env metadata. A trailing slash marks a directory tree. `api/`,
/// `test/`, `doc/`, `misc/` are deliberately omitted — no consumer reads them,
/// so they never reach the stage.
const TOOLCHAIN_SUPPORT: [&str; 5] = ["pkg/", "lib/", "src/", "go.env", "VERSION"];

/// `entries` under [`SDK_DIR`], relative to the toolchain package.
fn sdk_paths(entries: &[&str]) -> Vec<String> {
    entries.iter().map(|e| format!("{SDK_DIR}/{e}")).collect()
}

/// A package-relative output path as a `Path`, a trailing slash marking a tree.
fn pkg_output_path(pkg: &str, p: &str) -> Path {
    let full = crate::plugingo::parse_util::pkg_path(pkg, p);
    let content = if let Some(dir) = full.strip_suffix('/') {
        Content::DirPath(dir.to_string())
    } else {
        Content::FilePath(full)
    };
    Path {
        content,
        codegen_tree: CodegenMode::None,
        collect: true,
    }
}

/// Lookup key for a tarball SHA-256 in the provider's `checksums` config map:
/// `"<version>/<goos>/<goarch>"`, e.g. `"1.27.0/darwin/arm64"`. There is no
/// built-in checksum table — each version's checksum is supplied via config
/// (`checksums:` under the go plugin's `options:`), keeping the binary free of
/// release-specific data and letting users pin new versions without a source
/// change. Checksums are **optional**: a missing entry downloads the SDK
/// unverified (the driver logs a warning); supply one to enforce verification.
/// Sourced from <https://go.dev/dl/?mode=json>.
pub fn checksum_key(version: &str, goos: &str, goarch: &str) -> String {
    format!("{version}/{goos}/{goarch}")
}

/// Tarball download URL for `version` on `(goos, goarch)`.
pub fn sdk_url(version: &str, goos: &str, goarch: &str) -> String {
    format!("https://go.dev/dl/go{version}.{goos}-{goarch}.tar.gz")
}

/// Provider package holding the toolchain for `version`,
/// e.g. `@heph/go/toolchain/1.27.0`.
pub fn toolchain_pkg(version: &str) -> String {
    format!("{TOOLCHAIN_PKG_PREFIX}/{version}")
}

/// What a package under [`TOOLCHAIN_PKG_PREFIX`] names (D17): the synthesized
/// host toolchain, or a pinned release. Typed so `host` can never reach
/// [`sdk_url`] or a version parse as if it were a release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolchainPkg<'a> {
    /// `@heph/go/toolchain/host`: the `go.host_toolchain` launcher target.
    Host,
    /// `@heph/go/toolchain/<version>`, or the bare prefix for
    /// [`DEFAULT_GO_VERSION`]: the pinned SDK download.
    Pinned(&'a str),
}

/// Classify a toolchain package path, or `None` if `pkg` is not one.
/// `@heph/go/toolchain/1.27.0` → `Pinned("1.27.0")`; the bare
/// `@heph/go/toolchain` → `Pinned(DEFAULT_GO_VERSION)`;
/// `@heph/go/toolchain/host` → `Host`. Rejects nested paths.
pub fn version_from_pkg(pkg: &str) -> Option<ToolchainPkg<'_>> {
    if pkg == TOOLCHAIN_PKG_PREFIX {
        return Some(ToolchainPkg::Pinned(DEFAULT_GO_VERSION));
    }
    let rest = pkg.strip_prefix(TOOLCHAIN_PKG_PREFIX)?.strip_prefix('/')?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    if is_host(rest) {
        return Some(ToolchainPkg::Host);
    }
    Some(ToolchainPkg::Pinned(rest))
}

/// Driver of the synthesized host toolchain target (D5).
pub const HOST_TOOLCHAIN_DRIVER: &str = "go.host_toolchain";

/// `//@heph/go/toolchain/host:go`: the host toolchain as a target (D5). No
/// args: its def hash carries the host platform instead.
pub fn host_toolchain_addr() -> Addr {
    Addr::new(
        PkgBuf::from(toolchain_pkg(HOST)),
        TOOLCHAIN_NAME.to_string(),
        Default::default(),
    )
}

/// The `//@heph/go/toolchain/<version>:go` address. The toolchain runs on (and
/// is keyed by) the *host* platform — Go cross-compiles to any GOOS/GOARCH from
/// one SDK, so target factors never enter here.
pub fn toolchain_addr(version: &str) -> Addr {
    Addr::new(
        PkgBuf::from(toolchain_pkg(version)),
        TOOLCHAIN_NAME.to_string(),
        std::collections::BTreeMap::from([
            ("os".to_string(), current_goos()),
            ("arch".to_string(), current_goarch()),
        ]),
    )
}

/// Workspace-relative path the SDK for `version` is staged at in every consumer
/// sandbox, i.e. the value of `GOROOT`. Per-version so multiple toolchains can
/// coexist in one build graph without colliding.
pub fn staged_goroot(version: &str) -> String {
    format!("{}/{SDK_DIR}", toolchain_pkg(version))
}

/// The host toolchain, resolved **in the environment the tools will run in**.
///
/// `gotool = "host"` means "whatever `go` this build's environment provides".
/// Without a runner that is heph's own `PATH`, as it always was. With one it has
/// to be the runner's — reading heph's `PATH` there would compile with the
/// laptop's toolchain inside the named environment, under a cache key that
/// claims the environment's. That is a silently wrong build, not a degraded one.
///
/// `go env GOROOT` is asked *through the runner*, and the binary is taken as
/// `$GOROOT/bin/go` — the same derivation the shell prelude already uses for
/// host mode (`addr_util::go_goroot_prelude`), so the two paths cannot disagree
/// about which `go` a host build used.
///
/// One probe is a subprocess per target, which for a `go list`-heavy build is
/// the wrong order of magnitude — hence the cache. It holds a single slot: one
/// build uses one toolchain in one environment, so a single entry is very nearly
/// a 100% hit rate and cannot grow, and a key that does not match simply
/// re-probes. The lock is held **across** the probe so concurrent targets at
/// build start queue behind the first rather than each spawning their own.
#[derive(Default)]
pub(crate) struct HostGoCache {
    slot: tokio::sync::Mutex<Option<(String, (std::path::PathBuf, std::path::PathBuf))>>,
}

impl HostGoCache {
    async fn resolve(
        &self,
        runner: hexecrunner::RunnerRef<'_>,
        driver: &str,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<(std::path::PathBuf, std::path::PathBuf)> {
        // Two host builds under different runners are different toolchains, so
        // the runner is the key. `None` is the local host.
        let key = runner
            .addr
            .map(hmodel::htaddr::Addr::format)
            .unwrap_or_else(|| "local".to_string());
        let mut slot = self.slot.lock().await;
        if let Some((cached_key, resolved)) = slot.as_ref()
            && cached_key == &key
        {
            return Ok(resolved.clone());
        }
        let resolved = probe_host_go(runner, driver, ctoken).await?;
        *slot = Some((key, resolved.clone()));
        Ok(resolved)
    }
}

/// The directory of the scratch mount the host resolved and locked for `env`
/// (`GOCACHE`, `GOMODCACHE`). Always present for a target that references the
/// scratch: `--no-scratch` supplies an empty mount rather than none, so there is
/// nothing to fall back to and nothing to guess.
pub(crate) fn scratch_dir(
    req: &ManagedRunRequest<'_, '_>,
    env: &str,
) -> anyhow::Result<std::path::PathBuf> {
    req.request
        .scratch
        .iter()
        .find(|m| m.env == env)
        .map(|m| m.dir.clone())
        .with_context(|| {
            format!(
                "no {env} scratch mount: the host resolves and locks one for every \
                 target that references the shared cache, and `--no-scratch` supplies an \
                 empty one rather than none"
            )
        })
}

/// The base environment `go list` and `go tool compile` run under: the target
/// platform, the staged `GOROOT`, the shared `GOCACHE`, and the build config
/// pinned so it is the same in every sandbox. Each caller adds its own `PATH`
/// rule (and `go list` its fetch environment).
///
/// - `GOTOOLCHAIN=local` and `GOWORK=off` pin the toolchain to the staged SDK
///   and ignore any workspace `go.work`, whatever the host config.
/// - `GOENV=off`: a `go env -w` file under the host's `HOME` (a `GOFLAGS`, say)
///   would change what an action builds under the same key (D20).
/// - `CGO_ENABLED` is pinned rather than autodetected: autodetection is
///   `PATH`-dependent and drifts across hosts (an Ubuntu host with gcc on `PATH`
///   pulls `runtime/cgo` into the listing, but later link steps run without it,
///   breaking importcfg). It is `0` for every ordinary build and `1` only for a
///   race build off darwin ([`crate::plugingo::factors::cgo_required`]), the
///   same in the golist, compile and link sandboxes.
/// - `GOEXPERIMENT` only when the variant sets one.
pub(crate) fn go_tool_env(
    goos: &str,
    goarch: &str,
    race: bool,
    goexperiment: &[String],
    goroot: &std::path::Path,
    gocache: &std::path::Path,
) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = HashMap::new();
    env.insert("GOOS".to_string(), goos.to_string());
    env.insert("GOARCH".to_string(), goarch.to_string());
    env.insert("GOROOT".to_string(), goroot.to_string_lossy().into_owned());
    env.insert(
        "GOCACHE".to_string(),
        gocache.to_string_lossy().into_owned(),
    );
    env.insert("GOTOOLCHAIN".to_string(), "local".to_string());
    env.insert("GOWORK".to_string(), "off".to_string());
    env.insert("GOENV".to_string(), "off".to_string());
    env.insert(
        "CGO_ENABLED".to_string(),
        crate::plugingo::factors::cgo_enabled_value(goos, race).to_string(),
    );
    if !goexperiment.is_empty() {
        env.insert("GOEXPERIMENT".to_string(), goexperiment.join(","));
    }
    env
}

/// Ask the environment where its Go lives. See [`HostGoCache`].
async fn probe_host_go(
    runner: hexecrunner::RunnerRef<'_>,
    driver: &str,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<(std::path::PathBuf, std::path::PathBuf)> {
    // No runner: resolve from heph's own PATH exactly as before, so a workspace
    // that names no runner sees no change at all — including the error text when
    // there is no `go`.
    if runner.addr.is_none() {
        let go_bin = resolve_host_go()?;
        let goroot = host_goroot(&go_bin)?;
        return Ok((goroot, go_bin));
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
    // Name the runner in the failure. Under a runner the program that failed to
    // exec is the runner's, not `go` — a bare `No such file or directory` here
    // reads as "no Go toolchain" when it can equally mean the runner's own
    // prefix or launch command is missing.
    let via = runner
        .addr
        .map(|a| format!(" (via exec runner {})", a.format()))
        .unwrap_or_default();
    let out = crate::plugingo::tool_log::run_captured(
        // Bare name on purpose: the runner's `PATH` is what must resolve it, and
        // it is the same `PATH` that the `go` answering below is found on.
        std::path::Path::new("go"),
        vec!["env".into(), "GOROOT".into()],
        &HashMap::new(),
        &cwd,
        crate::plugingo::tool_log::ProcessGroup::Inherit,
        runner,
        ctoken,
    )
    .await
    .with_context(|| format!("{driver}: run `go env GOROOT`{via}"))?;
    if !out.status.success() {
        anyhow::bail!(
            "{driver}: `go env GOROOT` failed in the runner's environment: {}\n  \
             `gotool: \"host\"` takes the `go` that environment provides, so it must have one \
             on its PATH — install it there, or pin a toolchain with `gotool: \"<version>\"`.",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let goroot = String::from_utf8(out.stdout)
        .with_context(|| format!("{driver}: `go env GOROOT` output is not utf8"))?
        .trim()
        .to_string();
    if goroot.is_empty() {
        anyhow::bail!("{driver}: `go env GOROOT` returned empty in the runner's environment");
    }
    let goroot = std::path::PathBuf::from(goroot);
    let go_bin = goroot.join("bin").join("go");
    Ok((goroot, go_bin))
}

/// Resolve the host `go` binary from this process's `PATH` — used when the
/// provider selects `gotool = "host"`.
pub(crate) fn resolve_host_go() -> anyhow::Result<std::path::PathBuf> {
    let path = std::env::var_os("PATH")
        .ok_or_else(|| anyhow::anyhow!("go host toolchain: PATH not set"))?;
    for dir in std::env::split_paths(&path) {
        let cand = dir.join("go");
        if std::fs::metadata(&cand)
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return Ok(cand);
        }
    }
    anyhow::bail!("go host toolchain: `go` not found on PATH")
}

/// Query `GOROOT` from the host `go` binary.
pub(crate) fn host_goroot(go_bin: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    use anyhow::Context;
    let out = std::process::Command::new(go_bin)
        .args(["env", "GOROOT"])
        .output()
        .with_context(|| format!("run {go_bin:?} env GOROOT"))?;
    if !out.status.success() {
        anyhow::bail!(
            "`{go_bin:?} env GOROOT` failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let goroot = String::from_utf8(out.stdout)
        .context("go env GOROOT output is not utf8")?
        .trim()
        .to_string();
    if goroot.is_empty() {
        anyhow::bail!("`{go_bin:?} env GOROOT` returned empty");
    }
    Ok(std::path::PathBuf::from(goroot))
}

/// The input a target-ref toolchain (`gotool = "//pkg:go"`) staged its `gosdk`
/// dep as. The group holds exactly the one dep [`go_sdk_dep`] declares, so its
/// origin is the group's first.
///
/// [`go_sdk_dep`]: crate::plugingo::addr_util::go_sdk_dep
fn staged_gosdk(inputs: &[ManagedRunInput]) -> anyhow::Result<&ManagedRunInput> {
    let origin = crate::plugingo::deps::dep_origin(crate::plugingo::addr_util::GO_SDK_DEP_GROUP, 0);
    inputs
        .iter()
        .find(|m| m.input.origin_id == origin)
        .context("go toolchain: target `gosdk` dep not staged")
}

/// Resolve the `go` binary from a target-ref toolchain (`gotool = "//pkg:go"`)
/// staged into this sandbox via the `gosdk` dep. The dep's output is either a
/// full GOROOT tree (we pick its `bin/go`) or a single `go` binary (a hostbin or
/// nix wrapper); when both shapes appear, prefer a `.../bin/go`.
///
/// Synchronous and I/O-bound (it scans the dep's entry index): callers run it
/// on the blocking pool. `gosdk` is the content of the input [`staged_gosdk`]
/// picked, `unpack_root` where that input is staged.
pub(crate) fn resolve_target_go(
    gosdk: &dyn hcore::hartifactcontent::Content,
    unpack_root: &std::path::Path,
) -> anyhow::Result<std::path::PathBuf> {
    // Only paths are needed to locate the `go` binary — `entry_paths` is
    // header-only for tar-backed content, so we don't read the whole SDK tree
    // (~thousands of files) just to match a filename.
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    for rel in gosdk
        .entry_paths()
        .context("enumerate target toolchain output")?
    {
        if rel.file_name().and_then(|n| n.to_str()) == Some("go") {
            candidates.push(unpack_root.join(&rel));
        }
    }

    pick_go_binary(candidates).context("go toolchain: no `go` binary in target toolchain output")
}

/// Pick the `go` binary among the toolchain output's `go`-named entries,
/// preferring a `.../bin/go` (a full GOROOT tree) over a bare `go` wrapper
/// (hostbin/nix). Returns `None` when no candidate is present.
pub(crate) fn pick_go_binary(
    mut candidates: Vec<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    // `false` (parent is `bin`) sorts before `true`. Stable so ties keep input order.
    candidates.sort_by_key(|p| {
        p.parent()
            .and_then(|d| d.file_name())
            .and_then(|n| n.to_str())
            != Some("bin")
    });
    candidates.into_iter().next()
}

/// Resolve `(GOROOT, go binary)` for the toolchain selected by `version`, shared
/// by every driver that runs a `go` subprocess (`go_golist`, `go_compile`, …):
/// - **Host** (`gotool = "host"`): host `go` from `PATH`; GOROOT is what it reports.
/// - **Target** (`gotool = "//pkg:go"`): the `go` staged by the `gosdk` dep at a
///   path discovered from the dep's output; GOROOT is what it reports.
/// - **Hermetic** (`gotool = "1.27.0"`): the SDK staged at the deterministic
///   `staged_goroot` path under `sandbox_ws_dir`.
///
/// `driver` names the caller for the hermetic "not staged" error message.
pub(crate) async fn resolve_toolchain_go(
    version: &str,
    inputs: &[ManagedRunInput],
    sandbox_ws_dir: &std::path::Path,
    driver: &str,
    runner: hexecrunner::RunnerRef<'_>,
    host_go: &HostGoCache,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<(std::path::PathBuf, std::path::PathBuf)> {
    match classify(version) {
        Toolchain::Host => host_go.resolve(runner, driver, ctoken).await,
        Toolchain::Target(_) => {
            let gosdk = staged_gosdk(inputs)?;
            let content = std::sync::Arc::clone(&gosdk.input.artifact.content);
            let unpack_root = gosdk.unpack_root.clone();
            // Both steps block: the scan of the SDK's entry index for `go`,
            // then a spawn-and-wait on it. On the blocking pool, so neither
            // pins a runtime worker.
            hcore::blocking::run(move || {
                let go_bin = resolve_target_go(content.as_ref(), &unpack_root)?;
                let goroot = host_goroot(&go_bin)?;
                Ok((goroot, go_bin))
            })
            .await
        }
        Toolchain::Hermetic(v) => {
            let goroot = sandbox_ws_dir.join(staged_goroot(v));
            let go_bin = goroot.join("bin").join("go");
            if !go_bin.exists() {
                anyhow::bail!(
                    "{driver}: hermetic go binary missing at {go_bin:?} (gosdk dep not staged?)"
                );
            }
            Ok((goroot, go_bin))
        }
    }
}

// ---------------------------------------------------------------------
// The toolchain contract (I1, I2, D6): `go` by name among a tool's outputs,
// GOROOT by path arithmetic for a tree and from the probe for a launcher.
// ---------------------------------------------------------------------

/// The `unpack_root` a Go consumer stages its toolchain tool under (D11):
/// plugin-go's own, so nothing ties it to plugin-exec's.
pub(crate) const GO_TOOLS_UNPACK_ROOT: &str = "gotools";

/// The `origin_id` of the toolchain tool input: the tool group `go` (D8).
pub(crate) const TOOLCHAIN_TOOL_ORIGIN: &str = "tool|go|0";

/// The toolchain as a consumer declares it (I3): a hashed, staged `Tool`
/// input, read-only and staged per file, so the `go` file is placed inside the
/// tool tree rather than reached through a link out of it.
pub(crate) fn toolchain_tool_input(
    r#ref: hplugin::driver::TargetAddr,
) -> hplugin::driver::targetdef::Input {
    use hplugin::driver::targetdef::{Input, InputMode, InputOrigin};
    Input {
        r#ref,
        mode: InputMode::Tool,
        origin_id: TOOLCHAIN_TOOL_ORIGIN.to_string(),
        annotations: std::collections::BTreeMap::from([
            ("unpack_root".to_string(), GO_TOOLS_UNPACK_ROOT.to_string()),
            (
                hdriver_support::stage::READ_ONLY_ANNOTATION.to_string(),
                "true".to_string(),
            ),
            (
                hdriver_support::stage::STAGE_PER_FILE_ANNOTATION.to_string(),
                "true".to_string(),
            ),
        ]),
        hashed: true,
        runtime: true,
        origin: InputOrigin::Tools,
    }
}

/// The two shapes a toolchain is declared as (I1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shape {
    /// The origin carries `support_files`: a GOROOT tree.
    Tree,
    /// No `support_files`: a `go` that runs a Go installed elsewhere.
    Launcher,
}

impl Shape {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Tree => "tree",
            Self::Launcher => "launcher",
        }
    }

    /// Why the toolchain was read as this shape, for an error.
    fn why(self) -> &'static str {
        match self {
            Self::Tree => "it declares `support_files`, so it is read as a GOROOT tree",
            Self::Launcher => {
                "it declares no `support_files`, so it is read as a launcher whose GOROOT \
                 is what it reports for `go env GOROOT`"
            }
        }
    }
}

/// What a staged toolchain is, from its list and its declaration alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Staged {
    /// GOROOT is `go`'s grandparent, as staged in this sandbox.
    Tree {
        go: std::path::PathBuf,
        goroot: std::path::PathBuf,
    },
    /// GOROOT is the probe's answer (D23).
    Launcher { go: std::path::PathBuf },
}

impl Staged {
    pub(crate) fn shape(&self) -> Shape {
        match self {
            Self::Tree { .. } => Shape::Tree,
            Self::Launcher { .. } => Shape::Launcher,
        }
    }
}

/// The resolved toolchain a Go action runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GoToolchain {
    pub(crate) go: std::path::PathBuf,
    pub(crate) goroot: std::path::PathBuf,
}

/// How many staged files an error lists before it says how many more.
const STAGED_LISTED_MAX: usize = 20;

/// `paths` relative to `root` where they are under it, one per line, capped.
fn staged_listing(paths: &[std::path::PathBuf], root: &std::path::Path) -> String {
    if paths.is_empty() {
        return "  (nothing)".to_string();
    }
    let mut out = String::new();
    for p in paths.iter().take(STAGED_LISTED_MAX) {
        let shown = p.strip_prefix(root).unwrap_or(p);
        out.push_str(&format!("\n  {}", shown.display()));
    }
    if paths.len() > STAGED_LISTED_MAX {
        out.push_str(&format!(
            "\n  … and {} more",
            paths.len() - STAGED_LISTED_MAX
        ));
    }
    out
}

/// Classify a staged toolchain (I1, I2; "Finding `go` and GOROOT" steps 1–2).
///
/// `lines` are the toolchain origin's list lines; `has_support` is whether the
/// origin carries `Support` artifacts, which is the declaration that makes it a
/// tree. `root` is where the tool was unpacked, only to shorten paths in an
/// error. Blocking IO (one `stat` for a tree); spawns nothing.
pub(crate) fn classify_staged(
    toolchain: &str,
    root: &std::path::Path,
    mut lines: Vec<std::path::PathBuf>,
    has_support: bool,
) -> anyhow::Result<Staged> {
    let shape = if has_support {
        Shape::Tree
    } else {
        Shape::Launcher
    };
    lines.sort();
    lines.dedup();
    let mut gos = lines
        .iter()
        .filter(|p| p.file_name().is_some_and(|n| n == "go"));
    let (Some(go), None) = (gos.next(), gos.next()) else {
        let found = lines
            .iter()
            .filter(|p| p.file_name().is_some_and(|n| n == "go"))
            .count();
        let what = if found == 0 {
            "no output file named `go`".to_string()
        } else {
            format!("{found} output files named `go`")
        };
        anyhow::bail!(
            "Go toolchain {toolchain} staged {what}; a toolchain must have exactly one \
             (read as a {shape}: {why}).\n\
             Fix: make exactly one output of {toolchain} the `go` executable{tree_fix}.\n\
             It staged:{listing}",
            shape = shape.as_str(),
            why = shape.why(),
            tree_fix = if has_support {
                ", at `<GOROOT>/bin/go`, with the rest of the tree in `support_files`"
            } else {
                ""
            },
            listing = staged_listing(&lines, root),
        );
    };
    let go = go.clone();
    if !has_support {
        return Ok(Staged::Launcher { go });
    }

    let fix = "drop `support_files` to make it a launcher, or put `go` at \
               `<GOROOT>/bin/go` beside `<GOROOT>/pkg/tool`";
    let shown = go.strip_prefix(root).unwrap_or(&go).display().to_string();
    let bin = go.parent();
    if bin.and_then(|b| b.file_name()).is_none_or(|n| n != "bin") {
        anyhow::bail!(
            "Go toolchain {toolchain}: its `go` is at {shown}, not in a `bin/` directory \
             (read as a tree: {why}).\nFix: {fix}.",
            why = Shape::Tree.why(),
        );
    }
    let Some(goroot) = bin.and_then(std::path::Path::parent) else {
        anyhow::bail!(
            "Go toolchain {toolchain}: its `go` at {shown} has no GOROOT above `bin/` \
             (read as a tree: {why}).\nFix: {fix}.",
            why = Shape::Tree.why(),
        );
    };
    // `metadata` follows links: a `pkg` staged as a subtree link is a directory.
    let tool = goroot.join("pkg").join("tool");
    if !std::fs::metadata(&tool).is_ok_and(|m| m.is_dir()) {
        let goroot_shown = goroot.strip_prefix(root).unwrap_or(goroot).display();
        anyhow::bail!(
            "Go toolchain {toolchain}: its GOROOT {goroot_shown} (the `go` file's \
             grandparent) has no `pkg/tool` directory (read as a tree: {why}).\nFix: {fix}.",
            why = Shape::Tree.why(),
        );
    }
    Ok(Staged::Tree {
        goroot: goroot.to_path_buf(),
        go,
    })
}

/// Where a consumer's toolchain was staged, taken off the async side so a
/// blocking job can classify it ([`ToolchainInput::classify`]).
#[derive(Debug, Clone)]
pub(crate) struct ToolchainInput {
    /// The toolchain target, formatted, for errors and events.
    pub(crate) toolchain: String,
    list: std::path::PathBuf,
    unpack_root: std::path::PathBuf,
    has_support: bool,
}

impl ToolchainInput {
    /// The toolchain tool input of `origin` in `inputs`. Every member of a
    /// `group` used as the toolchain shares the origin and its list; any
    /// member's support files make it a tree (I1).
    pub(crate) fn from_inputs(inputs: &[ManagedRunInput], origin: &str) -> anyhow::Result<Self> {
        let mut of_origin = inputs.iter().filter(|m| m.input.origin_id == origin);
        let has_support = of_origin.clone().any(|m| {
            matches!(
                m.input.artifact.r#type,
                hplugin::driver::inputartifact::Type::Support
            )
        });
        let Some(dep) = of_origin.find(|m| {
            matches!(
                m.input.artifact.r#type,
                hplugin::driver::inputartifact::Type::Dep
            )
        }) else {
            anyhow::bail!("the Go toolchain tool input was not staged in the sandbox");
        };
        Ok(Self {
            toolchain: dep.input.source_addr.format(),
            list: dep.require_list_path()?.to_path_buf(),
            unpack_root: dep.unpack_root.clone(),
            has_support,
        })
    }

    /// Read the list and classify (blocking IO).
    pub(crate) fn classify(&self) -> anyhow::Result<Staged> {
        let lines = hdriver_support::driver_managed::read_listed_paths(&self.list)
            .with_context(|| format!("read the files Go toolchain {} staged", self.toolchain))?;
        classify_staged(&self.toolchain, &self.unpack_root, lines, self.has_support)
    }
}

/// The toolchain target a consumer stages as its `go` tool, for `gotool`: the
/// pinned SDK, the host toolchain target, or the named target, canonical.
pub(crate) fn toolchain_tool_addr(gotool: &str) -> anyhow::Result<Addr> {
    Ok(match classify(gotool) {
        Toolchain::Hermetic(v) => toolchain_addr(v),
        Toolchain::Host => host_toolchain_addr(),
        Toolchain::Target(raw) => hmodel::htaddr::parse_addr(raw)
            .with_context(|| format!("go provider: `gotool` {raw:?} is not a target address"))?,
    })
}

/// The `go` and GOROOT a managed Go driver runs ("Finding `go` and GOROOT"),
/// shared by `go.golist`, `go.compile`, `go.link` and `go.download`.
///
/// Reads the toolchain tool input ([`toolchain_tool_input`]) from `req`'s
/// inputs and, when the def carries one, the probe record `probe` resolves to
/// (D27: `${runtime_read://<probe>}`, `None` in pinned mode). The list read
/// and the tree's `pkg/tool` check run on the blocking pool.
///
/// Everything that borrows `req` happens before the returned future is
/// polled, so the future holds no borrow of it and a caller may take `req`
/// mutably (a `ToolLog`) while it awaits.
pub(crate) fn resolve_consumer_toolchain(
    req: &ManagedRunRequest<'_, '_>,
    probe: Option<&hplugin::driver::Deferred<String>>,
) -> impl std::future::Future<Output = anyhow::Result<GoToolchain>> + Send + use<> {
    use crate::plugingo::toolchain_probe::ProbeRecord;
    let prepared = (|| -> anyhow::Result<_> {
        let input = ToolchainInput::from_inputs(&req.inputs, TOOLCHAIN_TOOL_ORIGIN)?;
        let record = probe
            .map(|d| -> anyhow::Result<(String, ProbeRecord)> {
                let raw = req.request.resolve(d).with_context(|| {
                    format!(
                        "read the probe {} of Go toolchain {}",
                        d.raw(),
                        input.toolchain
                    )
                })?;
                let record = ProbeRecord::parse(raw.as_bytes(), d.raw(), &input.toolchain)?;
                Ok((d.raw().to_string(), record))
            })
            .transpose()?;
        Ok((input, record))
    })();
    async move {
        let (input, record) = prepared?;
        let toolchain = input.toolchain.clone();
        let staged = hcore::blocking::run(move || input.classify()).await?;
        let (probe, record) = record.unzip();
        resolve_go_toolchain(&toolchain, probe.as_deref(), staged, record.as_ref())
    }
}

/// Combine a consumer's own classification with the probe's record (D32): a
/// tree's GOROOT is its own arithmetic, a launcher's is the record's. A
/// disagreement fails naming both; a launcher without a record is a wiring bug.
pub(crate) fn resolve_go_toolchain(
    toolchain: &str,
    probe: Option<&str>,
    staged: Staged,
    record: Option<&crate::plugingo::toolchain_probe::ProbeRecord>,
) -> anyhow::Result<GoToolchain> {
    use crate::plugingo::toolchain_probe::ProbeRecord;
    let probe_name = probe.unwrap_or("(none)");
    let resolved = match (staged, record) {
        (Staged::Tree { go, goroot }, None | Some(ProbeRecord::Tree)) => {
            (GoToolchain { go, goroot }, ToolchainSource::Tree)
        }
        (Staged::Launcher { go }, Some(ProbeRecord::Launcher { goroot, .. })) => (
            GoToolchain {
                go,
                goroot: std::path::PathBuf::from(goroot),
            },
            ToolchainSource::ProbeTarget,
        ),
        (Staged::Launcher { .. }, None) => anyhow::bail!(
            "Go toolchain {toolchain} is a launcher ({why}), but this target reads no probe \
             of it, so its GOROOT is unknown",
            why = Shape::Launcher.why(),
        ),
        (staged, Some(record)) => anyhow::bail!(
            "Go toolchain {toolchain} is staged here as a {ours} ({why}), but its probe \
             {probe_name} recorded a {theirs}; the two read the same declaration, so one of \
             them is stale — rebuild the probe ({probe_name})",
            ours = staged.shape().as_str(),
            why = staged.shape().why(),
            theirs = record.shape().as_str(),
        ),
    };
    let (tc, source) = resolved;
    let shape = match source {
        ToolchainSource::Tree => Shape::Tree,
        ToolchainSource::ProbeTarget => Shape::Launcher,
    };
    toolchain_resolved_event(toolchain, shape, &tc.goroot, source);
    Ok(tc)
}

// ---------------------------------------------------------------------
// The probe environment (D15, D30) and the probe itself.
// ---------------------------------------------------------------------

/// The script every GOROOT probe runs under `/bin/sh` (D30): `GOROOT` is unset
/// *inside* the runner, which a target's env cannot do, then `$0` (the `go` to
/// ask) reports GOROOT and GOVERSION.
pub(crate) const PROBE_SCRIPT: &str = r#"unset GOROOT; exec "$0" env GOROOT GOVERSION"#;

/// The fixed probe environment (D15). Never the calling action's: the cached
/// answer must not depend on which driver probed first.
pub(crate) fn probe_env() -> HashMap<String, String> {
    HashMap::from([
        ("GOTOOLCHAIN".to_string(), "local".to_string()),
        ("GOWORK".to_string(), "off".to_string()),
        ("GOENV".to_string(), "off".to_string()),
    ])
}

/// What a `go` reported in the probe environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProbedGo {
    pub(crate) goroot: String,
    pub(crate) goversion: String,
}

/// A GOROOT a probe may record: absolute, one line, no control bytes (D32).
pub(crate) fn check_probed_goroot(goroot: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !goroot.is_empty(),
        "`go env GOROOT` reported an empty GOROOT"
    );
    anyhow::ensure!(
        !goroot.chars().any(char::is_control),
        "`go env GOROOT` reported a GOROOT with a line break or control byte: {goroot:?}"
    );
    anyhow::ensure!(
        goroot.starts_with('/'),
        "`go env GOROOT` reported a GOROOT that is not absolute: {goroot:?}"
    );
    Ok(())
}

/// Parse `go env GOROOT GOVERSION`'s stdout: exactly two lines.
pub(crate) fn parse_probe_output(stdout: Vec<u8>) -> anyhow::Result<ProbedGo> {
    let text = String::from_utf8(stdout)
        .map_err(|e| anyhow::anyhow!("`go env GOROOT GOVERSION` printed non-UTF-8 output: {e}"))?;
    let body = text.strip_suffix('\n').unwrap_or(&text);
    let mut lines = body.split('\n');
    let (Some(goroot), Some(goversion), None) = (lines.next(), lines.next(), lines.next()) else {
        anyhow::bail!(
            "`go env GOROOT GOVERSION` must print two lines, GOROOT then GOVERSION; it printed \
             {text:?}"
        );
    };
    check_probed_goroot(goroot)?;
    anyhow::ensure!(
        !goversion.is_empty() && !goversion.chars().any(char::is_control),
        "`go env GOVERSION` reported {goversion:?}, not a version"
    );
    Ok(ProbedGo {
        goroot: goroot.to_string(),
        goversion: goversion.to_string(),
    })
}

/// Ask `go` (a path, or a bare `go` the runner's `PATH` resolves) for its
/// GOROOT and GOVERSION in the probe environment, in `cwd`, through `runner`
/// (I8). Fails with `go`'s stderr on a non-zero exit.
pub(crate) async fn probe_go_env(
    go: &std::path::Path,
    cwd: &std::path::Path,
    runner: hexecrunner::RunnerRef<'_>,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<ProbedGo> {
    let out = crate::plugingo::tool_log::run_captured(
        std::path::Path::new("/bin/sh"),
        vec![
            "-c".into(),
            PROBE_SCRIPT.into(),
            go.as_os_str().to_os_string(),
        ],
        &probe_env(),
        cwd,
        crate::plugingo::tool_log::ProcessGroup::Inherit,
        runner,
        ctoken,
    )
    .await
    .with_context(|| format!("run `{} env GOROOT GOVERSION`", go.display()))?;
    if !out.status.success() {
        anyhow::bail!(
            "`{} env GOROOT GOVERSION` failed ({}): {}",
            go.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    parse_probe_output(out.stdout)
}

// ---------------------------------------------------------------------
// Events (D33): typed, with a stable `reason`.
// ---------------------------------------------------------------------

/// Why a toolchain was pulled or probed. Its `as_str` is a stable contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolchainEventReason {
    /// A consumer missed and ran, so it pulled the toolchain.
    ConsumerExecuted,
    /// The probe (or a cached host toolchain) had no entry and ran.
    ProbeCacheMiss,
    /// The uncached host toolchain ran, once per request.
    PerRequestHost,
}

impl ToolchainEventReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ConsumerExecuted => "consumer_executed",
            Self::ProbeCacheMiss => "probe_cache_miss",
            Self::PerRequestHost => "per_request_host",
        }
    }
}

/// Host mode's caching regime (D26, D33).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostRegime {
    /// No runner: never cached, runs once per request.
    Uncached,
    /// Under a runner: cached, keyed by the runner's fingerprint.
    RunnerFingerprint,
}

impl HostRegime {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Uncached => "host:uncached",
            Self::RunnerFingerprint => "host:runner-fingerprint",
        }
    }

    /// The regime of a host toolchain under `runner` (`None`: no runner).
    pub(crate) fn of(runner: Option<&hplugin::driver::TargetAddr>) -> Self {
        if runner.is_some() {
            Self::RunnerFingerprint
        } else {
            Self::Uncached
        }
    }
}

/// Where a resolved GOROOT came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolchainSource {
    Tree,
    ProbeTarget,
}

impl ToolchainSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Tree => "tree",
            Self::ProbeTarget => "probe target",
        }
    }
}

/// A probe (or the host toolchain) ran. `host` is the regime when the
/// toolchain is the host one.
pub(crate) fn toolchain_probe_event(
    target: &str,
    toolchain: &str,
    reason: ToolchainEventReason,
    host: Option<HostRegime>,
) {
    tracing::info!(
        target = target,
        toolchain = toolchain,
        reason = reason.as_str(),
        regime = host.map(HostRegime::as_str),
        "go toolchain probe ran"
    );
}

/// One per resolved toolchain (D33): pulled because its consumer executed.
fn toolchain_resolved_event(
    toolchain: &str,
    shape: Shape,
    goroot: &std::path::Path,
    source: ToolchainSource,
) {
    tracing::debug!(
        toolchain = toolchain,
        shape = shape.as_str(),
        goroot = %goroot.display(),
        source = source.as_str(),
        reason = ToolchainEventReason::ConsumerExecuted.as_str(),
        "go toolchain resolved"
    );
}

/// Build the `TargetSpec` for the toolchain download target for `version`.
/// `host_goos` / `host_goarch` are the platform the SDK runs on; `sha256` is the
/// expected tarball checksum the caller resolved from the provider's `checksums`
/// config (see [`checksum_key`]).
pub fn build_spec(
    addr: Addr,
    version: &str,
    host_goos: &str,
    host_goarch: &str,
    sha256: &str,
) -> TargetSpec {
    let mut config: HashMap<String, Value> = HashMap::new();
    config.insert("version".to_string(), Value::String(version.to_string()));
    config.insert("goos".to_string(), Value::String(host_goos.to_string()));
    config.insert("goarch".to_string(), Value::String(host_goarch.to_string()));
    config.insert("sha256".to_string(), Value::String(sha256.to_string()));
    // The tools are the outputs, the rest of the tree is support files (D7):
    // consumers stage it per file as a tool (I3), so `go` lands inside the tree.
    let list = |paths: Vec<String>| Value::List(paths.into_iter().map(Value::String).collect());
    config.insert(
        "out".to_string(),
        Value::Map(HashMap::from([(
            String::new(),
            list(sdk_paths(&TOOLCHAIN_TOOLS)),
        )])),
    );
    config.insert(
        "support_files".to_string(),
        list(sdk_paths(&TOOLCHAIN_SUPPORT)),
    );

    TargetSpec {
        addr,
        driver: TOOLCHAIN_DRIVER.to_string(),
        config,
        labels: vec!["go-toolchain".to_string()],
        ..Default::default()
    }
}

/// Config for a `go_toolchain` target (engine-generated by the Go provider).
#[derive(Spec)]
struct GoToolchainSpec {
    /// Pinned Go release, e.g. `1.27.0`.
    #[spec(required)]
    version: String,
    /// Host GOOS the SDK runs on.
    #[spec(required)]
    goos: String,
    /// Host GOARCH the SDK runs on.
    #[spec(required)]
    goarch: String,
    /// Expected SHA-256 of the downloaded tarball (hex). Empty = download
    /// unverified (no `checksums` entry was configured for this version/platform).
    #[spec(required)]
    sha256: String,
    /// Declared outputs (the SDK's tools), grouped by name → list of
    /// package-relative paths.
    out: HashMap<String, Vec<String>>,
    /// The rest of the GOROOT tree, package-relative (D7).
    support_files: Vec<String>,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 1 cpu. Never hashed.
    resources: hplugin::driver::Resources,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct GoToolchainDef {
    version: String,
    goos: String,
    goarch: String,
    sha256: String,
    /// The declared partition (D7): output groups and their paths, sorted by
    /// group, then the support files. Which file is a tool and which a support
    /// file decides how a consumer reads the SDK, so it is hashed.
    out: Vec<(String, Vec<String>)>,
    support_files: Vec<String>,
}

/// Bump to invalidate cached toolchain artifacts when the extract layout or
/// output-group partitioning changes. v2: split into `""`/`"tool"` groups.
/// v4: tools `go/bin/{go,gofmt}` and the rest of the tree as support files.
const GO_TOOLCHAIN_FORMAT_VERSION: u32 = 4;

impl Hash for GoToolchainDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        GO_TOOLCHAIN_FORMAT_VERSION.hash(state);
        self.version.hash(state);
        self.goos.hash(state);
        self.goarch.hash(state);
        self.sha256.hash(state);
        self.out.hash(state);
        self.support_files.hash(state);
    }
}

pub struct GoToolchainDriver;

#[async_trait]
impl ManagedDriver for GoToolchainDriver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "toolchain".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        GoToolchainSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let pkg = req.target_spec.addr.package.clone();
        let pkg_str = pkg.as_str();

        let spec =
            GoToolchainSpec::from(&req.target_spec.config).context("parse go_toolchain config")?;

        let mut out: Vec<(String, Vec<String>)> = spec.out.into_iter().collect();
        out.sort();
        let def = GoToolchainDef {
            version: spec.version,
            goos: spec.goos,
            goarch: spec.goarch,
            sha256: spec.sha256,
            out,
            support_files: spec.support_files,
        };

        let hash =
            crate::plugingo::parse_util::def_hash("go_toolchain", &req.target_spec.addr, &def);

        // Output paths are workspace-relative: prepend the owning package, and
        // classify a trailing-slash entry as a directory tree.
        let outputs = def
            .out
            .iter()
            .map(|(group, paths)| Output {
                group: group.clone(),
                paths: paths.iter().map(|p| pkg_output_path(pkg_str, p)).collect(),
            })
            .collect();
        let support_files = def
            .support_files
            .iter()
            .map(|p| pkg_output_path(pkg_str, p))
            .collect();

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                // No inputs: the SDK is fetched from the network, not from
                // other targets or the host filesystem.
                outputs,
                support_files,
                cache: CacheConfig::on(true),
                hash,
                resources: spec.resources,
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let def = req.request.target.def_de::<GoToolchainDef>();
        let url = sdk_url(&def.version, &def.goos, &def.goarch);
        let dest = req.sandbox_pkg_dir.clone();
        // The sandbox root, outside the workspace dir outputs are collected
        // from, so the tarball can never end up in an artifact.
        let tarball = req.sandbox_dir.join("go-sdk.tar.gz");
        let expected = def.sha256.clone();
        let version = def.version.clone();

        // Download + verify + extract is blocking IO/CPU; keep it off the async
        // runtime. Cancellation is honored by racing the join handle against the
        // token (the blocking work itself can't be interrupted mid-syscall, but
        // we stop awaiting it promptly on cancel).
        let work = tokio::task::spawn_blocking(move || {
            download_verify_extract(&url, &expected, &version, &tarball, &dest)
        });

        let extract = async {
            work.await
                .context("go toolchain download task panicked")?
                .with_context(|| format!("provision Go {} SDK", def.version))
        };

        tokio::select! {
            r = extract => r?,
            () = ctoken.cancelled() => anyhow::bail!("go toolchain download cancelled"),
        }

        Ok(ManagedRunResponse::default())
    }
}

/// Download `url` to `tarball`, verify it against `expected_sha256`, and
/// extract the SDK tree into `dest` (producing `dest/go/...`). Pure blocking
/// work. The tarball streams to disk rather than memory, and is checked
/// before anything is unpacked from it.
fn download_verify_extract(
    url: &str,
    expected_sha256: &str,
    version: &str,
    tarball: &std::path::Path,
    dest: &std::path::Path,
) -> anyhow::Result<()> {
    let extracted = download_verified(url, expected_sha256, version, tarball)
        .and_then(|f| extract_sdk(f, version, dest));
    if let Err(rm_err) = std::fs::remove_file(tarball) {
        tracing::debug!(path = ?tarball, error = %rm_err, "remove Go SDK tarball");
    }
    extracted
}

/// Stream `url` into `tarball` and verify its checksum, returning the file
/// rewound for reading.
fn download_verified(
    url: &str,
    expected_sha256: &str,
    version: &str,
    tarball: &std::path::Path,
) -> anyhow::Result<std::fs::File> {
    use std::io::Seek;

    let mut f = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(tarball)
        .with_context(|| format!("create {tarball:?}"))?;
    let got = hfetch::get_sha256(url, &mut std::io::BufWriter::new(&mut f))
        .with_context(|| format!("download Go {version} SDK"))?;
    verify_checksum(expected_sha256, &got, version, url)?;
    f.rewind().with_context(|| format!("rewind {tarball:?}"))?;
    Ok(f)
}

/// Unpack a verified SDK tarball into `dest` and check the promised layout.
fn extract_sdk(
    tarball: std::fs::File,
    version: &str,
    dest: &std::path::Path,
) -> anyhow::Result<()> {
    let gz = flate2::read::GzDecoder::new(std::io::BufReader::new(tarball));
    let mut archive = tar::Archive::new(gz);
    archive.set_preserve_permissions(true);
    archive
        .unpack(dest)
        .with_context(|| format!("extract Go {version} SDK into {dest:?}"))?;

    // Sanity-check the layout we promise downstream consumers.
    let go_bin = dest.join(SDK_DIR).join("bin").join("go");
    if !go_bin.exists() {
        anyhow::bail!("extracted Go SDK is missing {go_bin:?}");
    }
    Ok(())
}

/// Compare the downloaded tarball's `got` SHA-256 against the `expected` one.
/// Checksum verification is optional: an empty `expected` (no `checksums` entry
/// configured for this version/platform) means the SDK is downloaded
/// **unverified** — allowed, but logged as a warning since it drops the
/// supply-chain guarantee. A non-empty `expected` that doesn't match fails the
/// build closed.
fn verify_checksum(expected: &str, got: &str, version: &str, url: &str) -> anyhow::Result<()> {
    if expected.is_empty() {
        tracing::warn!(
            version,
            url,
            "downloading Go {version} SDK without checksum verification — no `checksums` entry \
             configured for this version/platform; add one (sha256 from \
             https://go.dev/dl/?mode=json) to restore the supply-chain guarantee"
        );
        return Ok(());
    }
    if got != expected {
        anyhow::bail!(
            "Go {version} SDK checksum mismatch for {url}: expected {expected}, got {got}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod host_go_tests {
    use super::*;
    use hexecrunner::{PrepareOutcome, RunnerHost, RunnerRef, SpecRewrite};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Stands in for "the environment the runner describes".
    ///
    /// Its whole job is to answer a bare `go` with a `go` that is **not** on
    /// heph's `PATH` — which is precisely the thing `gotool = "host"` under a
    /// runner has to get right, and precisely what it got wrong before: the
    /// binary was resolved from heph's own `PATH` and then executed inside the
    /// runner's environment.
    struct FakeEnv {
        go: std::path::PathBuf,
        probes: Arc<AtomicUsize>,
        /// The registry is process-global and every test in this binary installs
        /// into it, so a host that claimed every request would serve its
        /// neighbours' too. Each test gets its own request id.
        request_id: String,
    }

    #[async_trait]
    impl RunnerHost for FakeEnv {
        fn owns(&self, request_id: &str) -> bool {
            request_id == self.request_id
        }
        fn alive(&self) -> bool {
            true
        }
        async fn prepare(
            &self,
            _request_id: &str,
            _addr: &Addr,
            mut rewrite: SpecRewrite,
            _tty: bool,
            _ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<PrepareOutcome> {
            assert_eq!(
                rewrite.program,
                std::path::PathBuf::from("go"),
                "the probe must ask the environment for a bare `go`, not hand it a host path"
            );
            self.probes.fetch_add(1, Ordering::SeqCst);
            rewrite.program = self.go.clone();
            Ok(PrepareOutcome {
                rewrite,
                supplies_environment: true,
            })
        }
    }

    /// A `go` that reports `goroot` and nothing else.
    fn fake_go(dir: &std::path::Path, goroot: &str) -> std::path::PathBuf {
        let go = dir.join("fake-go");
        std::fs::write(&go, format!("#!/bin/sh\necho {goroot}\n")).expect("write fake go");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&go, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        go
    }

    fn addr() -> Addr {
        Addr::new(
            PkgBuf::from("tools/devenv"),
            "runner".to_string(),
            Default::default(),
        )
    }

    /// **The fix.** `GOROOT` comes from the `go` the *runner's* environment
    /// provides, and the binary is that environment's, not the host's.
    #[tokio::test]
    async fn host_mode_under_a_runner_asks_the_runners_go() {
        const REQ: &str = "req-host-go";
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let probes = Arc::new(AtomicUsize::new(0));
        hexecrunner::install_host(Arc::new(FakeEnv {
            go: fake_go(dir.path(), "/env/goroot"),
            probes: Arc::clone(&probes),
            request_id: REQ.to_string(),
        }));

        let ct = hcore::hasync::StdCancellationToken::new();
        let a = addr();
        let cache = HostGoCache::default();
        let (goroot, go_bin) = cache
            .resolve(RunnerRef::target(REQ, &a), "go.golist", &ct)
            .await
            .expect("resolve");

        assert_eq!(goroot, std::path::PathBuf::from("/env/goroot"));
        assert_eq!(
            go_bin,
            std::path::PathBuf::from("/env/goroot/bin/go"),
            "the binary must be derived from the environment's GOROOT, the same way the shell \
             prelude does it"
        );
        assert_eq!(probes.load(Ordering::SeqCst), 1);
    }

    /// One probe serves the whole build. Without this a `go list`-heavy build
    /// pays a subprocess per package for a value that cannot change within it.
    #[tokio::test]
    async fn the_probe_is_paid_once_per_environment() {
        const REQ: &str = "req-once";
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let probes = Arc::new(AtomicUsize::new(0));
        hexecrunner::install_host(Arc::new(FakeEnv {
            go: fake_go(dir.path(), "/env/goroot"),
            probes: Arc::clone(&probes),
            request_id: REQ.to_string(),
        }));

        let ct = hcore::hasync::StdCancellationToken::new();
        let a = addr();
        let cache = HostGoCache::default();
        for _ in 0..5 {
            cache
                .resolve(RunnerRef::target(REQ, &a), "go.golist", &ct)
                .await
                .expect("resolve");
        }
        assert_eq!(
            probes.load(Ordering::SeqCst),
            1,
            "five targets in one environment must share one probe"
        );
    }

    /// **No runner: nothing changes.** A workspace that names none must still
    /// resolve from heph's own `PATH` and report the same `GOROOT` it always
    /// did — this path is not routed through a runner at all, and the whole
    /// change is meant to be invisible to it.
    #[tokio::test]
    async fn host_mode_without_a_runner_still_uses_this_process_path() {
        let Ok(expected) = resolve_host_go() else {
            eprintln!("skipping: no `go` on PATH to compare against");
            return;
        };
        let ct = hcore::hasync::StdCancellationToken::new();
        let (goroot, go_bin) = HostGoCache::default()
            .resolve(RunnerRef::local(), "go.golist", &ct)
            .await
            .expect("resolve");
        assert_eq!(go_bin, expected);
        assert_eq!(goroot, host_goroot(&expected).expect("goroot"));
    }

    /// A different runner is a different toolchain, so it must not be served
    /// the previous one's answer — the cache is keyed on the runner, and a
    /// single slot must re-probe rather than return a stale GOROOT.
    #[tokio::test]
    async fn a_different_runner_re_probes() {
        const REQ: &str = "req-reprobe";
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let probes = Arc::new(AtomicUsize::new(0));
        hexecrunner::install_host(Arc::new(FakeEnv {
            go: fake_go(dir.path(), "/env/goroot"),
            probes: Arc::clone(&probes),
            request_id: REQ.to_string(),
        }));

        let ct = hcore::hasync::StdCancellationToken::new();
        let cache = HostGoCache::default();
        let one = addr();
        let two = Addr::new(
            PkgBuf::from("tools/other"),
            "runner".to_string(),
            Default::default(),
        );
        cache
            .resolve(RunnerRef::target(REQ, &one), "go.golist", &ct)
            .await
            .expect("one");
        cache
            .resolve(RunnerRef::target(REQ, &two), "go.golist", &ct)
            .await
            .expect("two");
        assert_eq!(probes.load(Ordering::SeqCst), 2);
    }

    /// Content listing a fixed set of paths; the target-ref resolver reads
    /// only `entry_paths`. Records whether that scan ran inside a
    /// `hcore::blocking::run` job (`None` until it runs).
    struct Paths(Vec<std::path::PathBuf>, std::sync::Mutex<Option<bool>>);

    impl hcore::hartifactcontent::Content for Paths {
        fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
            anyhow::bail!("unused")
        }
        fn walk(
            &self,
        ) -> anyhow::Result<
            Box<dyn Iterator<Item = anyhow::Result<hcore::hartifactcontent::WalkEntry>> + '_>,
        > {
            anyhow::bail!("unused")
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok(String::new())
        }
        fn entry_paths(&self) -> anyhow::Result<Vec<std::path::PathBuf>> {
            *self.1.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(hcore::blocking::in_blocking_job());
            Ok(self.0.clone())
        }
    }

    /// `gotool = "//pkg:go"`: the staged `go` is asked for its GOROOT, and the
    /// binary is the staged one. Both the scan of the SDK's entry index and the
    /// probe run on the blocking pool, not on a runtime worker.
    #[tokio::test]
    async fn target_mode_asks_the_staged_go_for_goroot() {
        use hplugin::driver::inputartifact::{InputArtifact, Type};
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let go = fake_go(dir.path(), "/staged/goroot");
        std::fs::rename(&go, dir.path().join("go")).expect("rename fake go");
        let origin =
            crate::plugingo::deps::dep_origin(crate::plugingo::addr_util::GO_SDK_DEP_GROUP, 0);
        let paths = Arc::new(Paths(
            vec![std::path::PathBuf::from("go")],
            std::sync::Mutex::new(None),
        ));
        let input = ManagedRunInput {
            input: hplugin::driver::RunInput {
                artifact: InputArtifact {
                    r#type: Type::Dep,
                    origin_id: origin.clone(),
                    content: Arc::clone(&paths) as Arc<dyn hcore::hartifactcontent::Content>,
                },
                origin_id: origin,
                source_addr: addr(),
                filters: vec![],
                annotations: Default::default(),
            },
            list_path: None,
            unpack_root: dir.path().to_path_buf(),
        };

        let ct = hcore::hasync::StdCancellationToken::new();
        let (goroot, go_bin) = resolve_toolchain_go(
            "//tools:go",
            std::slice::from_ref(&input),
            dir.path(),
            "go.golist",
            RunnerRef::local(),
            &HostGoCache::default(),
            &ct,
        )
        .await
        .expect("resolve");
        assert_eq!(goroot, std::path::PathBuf::from("/staged/goroot"));
        assert_eq!(go_bin, dir.path().join("go"));
        let scanned_in_job = *paths.1.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            scanned_in_job,
            Some(true),
            "the SDK entry scan must run inside a blocking::run job (None = never scanned)"
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A consumer's def declares exactly one toolchain input: the tool `go`,
    /// `toolchain` (formatted), hashed, read-only and staged per file (I3).
    pub(crate) fn assert_declares_toolchain_tool(def: &TargetDef, toolchain: &str) {
        let mut tools = def
            .inputs
            .iter()
            .filter(|i| i.origin_id == TOOLCHAIN_TOOL_ORIGIN);
        let (Some(tool), None) = (tools.next(), tools.next()) else {
            let origins: Vec<_> = def.inputs.iter().map(|i| &i.origin_id).collect();
            panic!("exactly one toolchain input, among {origins:?}");
        };
        assert!(matches!(
            tool.mode,
            hplugin::driver::targetdef::InputMode::Tool
        ));
        assert_eq!(tool.r#ref.r#ref.format(), toolchain);
        assert!(tool.hashed && tool.runtime);
        for key in [
            hdriver_support::stage::READ_ONLY_ANNOTATION,
            hdriver_support::stage::STAGE_PER_FILE_ANNOTATION,
        ] {
            assert_eq!(
                tool.annotations.get(key).map(String::as_str),
                Some("true"),
                "{key}"
            );
        }
        assert!(
            !def.inputs.iter().any(|i| i.origin_id.contains("gosdk")),
            "no `gosdk` dep (D8)"
        );
    }

    /// `(gotool, the toolchain address a consumer stages)` for each mode.
    pub(crate) fn gotool_cases() -> [(&'static str, String); 3] {
        [
            ("1.27.4", toolchain_addr("1.27.4").format()),
            (HOST, host_toolchain_addr().format()),
            ("//tools/go:go", "//tools/go:go".to_string()),
        ]
    }

    #[test]
    fn test_checksum_key_format() {
        assert_eq!(
            checksum_key("1.27.0", "darwin", "arm64"),
            "1.27.0/darwin/arm64"
        );
    }

    #[test]
    fn test_verify_checksum_empty_expected_skips() {
        // No configured checksum → unverified download is allowed (warns).
        assert!(verify_checksum("", "anything", "1.27.0", "http://x").is_ok());
    }

    #[test]
    fn test_verify_checksum_match_ok_mismatch_fails() {
        assert!(verify_checksum("abc", "abc", "1.27.0", "http://x").is_ok());
        let err = verify_checksum("abc", "def", "1.27.0", "http://x").unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"));
    }

    #[test]
    fn test_sdk_url_format() {
        assert_eq!(
            sdk_url("1.25.0", "linux", "amd64"),
            "https://go.dev/dl/go1.25.0.linux-amd64.tar.gz"
        );
    }

    #[test]
    fn test_version_from_pkg() {
        // A version that is deliberately *not* `DEFAULT_GO_VERSION`, so the
        // explicit case cannot pass by accidentally agreeing with the default
        // the bare-prefix case below asserts.
        assert_eq!(
            version_from_pkg("@heph/go/toolchain/1.25.0"),
            Some(ToolchainPkg::Pinned("1.25.0"))
        );
        // Bare package defaults.
        assert_eq!(
            version_from_pkg("@heph/go/toolchain"),
            Some(ToolchainPkg::Pinned(DEFAULT_GO_VERSION))
        );
        // Not a toolchain package, or nested.
        assert_eq!(version_from_pkg("mylib"), None);
        assert_eq!(version_from_pkg("@heph/go/toolchain/1.27.0/extra"), None);
    }

    /// D17, O3: `host` is classified, never handed out as a release, and the
    /// probe package is not a toolchain package at all.
    #[test]
    fn host_package_is_not_a_version() {
        assert_eq!(
            version_from_pkg("@heph/go/toolchain/host"),
            Some(ToolchainPkg::Host)
        );
        assert_eq!(
            version_from_pkg("@heph/go/toolchain/1.25.0"),
            Some(ToolchainPkg::Pinned("1.25.0"))
        );
        assert_eq!(
            version_from_pkg("@heph/go/toolchain/host/x"),
            None,
            "nested under host is nothing"
        );
        assert_eq!(version_from_pkg("@heph/go/probe"), None);
        assert_eq!(
            host_toolchain_addr().format(),
            "//@heph/go/toolchain/host:go"
        );
    }

    const TC: &str = "//tc:go";

    fn err_text(r: anyhow::Result<Staged>) -> String {
        match r {
            Ok(s) => panic!("expected a contract error, got {s:?}"),
            Err(e) => format!("{e:#}"),
        }
    }

    /// D6: `go` is the one listed file named `go`; none and two are errors
    /// naming the toolchain and what it staged; a duplicated line is one file.
    #[test]
    fn go_is_found_by_name_among_tool_outputs() {
        let root = std::path::Path::new("/sb/exec_gotools");
        let p = |s: &str| root.join(s);
        assert_eq!(
            classify_staged(
                TC,
                root,
                vec![p("bin/gofmt"), p("bin/go"), p("README")],
                false
            )
            .expect("one go"),
            Staged::Launcher { go: p("bin/go") }
        );
        assert_eq!(
            classify_staged(TC, root, vec![p("bin/go"), p("bin/go")], false).expect("dup"),
            Staged::Launcher { go: p("bin/go") }
        );
        let none = err_text(classify_staged(TC, root, vec![p("bin/gofmt")], false));
        assert!(none.contains(TC), "{none}");
        assert!(none.contains("no output file named `go`"), "{none}");
        assert!(
            none.contains("\n  bin/gofmt"),
            "lists what it staged: {none}"
        );
        let two = err_text(classify_staged(TC, root, vec![p("a/go"), p("b/go")], false));
        assert!(two.contains("2 output files named `go`"), "{two}");
        assert!(two.contains("a/go") && two.contains("b/go"), "{two}");
    }

    /// I1, I2 for trees: GOROOT is `go`'s grandparent, `bin/` its parent, and
    /// `<GOROOT>/pkg/tool` a directory, a link to one included. No subprocess:
    /// the `go` files here are not executable.
    #[test]
    fn tree_goroot_is_the_go_files_grandparent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let touch = |rel: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(&p, "not a program").expect("write");
            p
        };
        let go = touch("sdk/bin/go");
        std::fs::create_dir_all(root.join("sdk/pkg/tool")).expect("pkg/tool");
        assert_eq!(
            classify_staged(TC, root, vec![go.clone()], true).expect("tree"),
            Staged::Tree {
                go,
                goroot: root.join("sdk")
            }
        );

        let misplaced = touch("flat/go");
        std::fs::create_dir_all(root.join("pkg/tool")).expect("pkg/tool");
        let e = err_text(classify_staged(TC, root, vec![misplaced], true));
        assert!(e.contains("not in a `bin/` directory"), "{e}");

        let no_tool = touch("bare/bin/go");
        let e = err_text(classify_staged(TC, root, vec![no_tool], true));
        assert!(e.contains("no `pkg/tool` directory"), "{e}");

        let linked = touch("linked/bin/go");
        std::fs::create_dir_all(root.join("elsewhere/tool")).expect("tool");
        std::os::unix::fs::symlink(root.join("elsewhere"), root.join("linked/pkg"))
            .expect("symlink");
        assert_eq!(
            classify_staged(TC, root, vec![linked.clone()], true).expect("pkg a link"),
            Staged::Tree {
                go: linked,
                goroot: root.join("linked")
            }
        );
    }

    /// Diagnosability: every contract error names the toolchain, the shape it
    /// was read as, why, and the fix.
    #[test]
    fn contract_errors_name_shape_reason_and_fix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let tree = err_text(classify_staged(TC, root, vec![root.join("bin/go")], true));
        for want in [
            TC,
            "read as a tree",
            "declares `support_files`",
            "Fix: drop `support_files` to make it a launcher",
            "`<GOROOT>/bin/go`",
        ] {
            assert!(tree.contains(want), "{want:?} missing from: {tree}");
        }
        let launcher = err_text(classify_staged(TC, root, vec![], false));
        for want in [
            TC,
            "read as a launcher",
            "declares no `support_files`",
            "Fix: make exactly one output",
            "(nothing)",
        ] {
            assert!(launcher.contains(want), "{want:?} missing from: {launcher}");
        }
        let tree_none = err_text(classify_staged(TC, root, vec![], true));
        assert!(tree_none.contains("read as a tree"), "{tree_none}");
        assert!(tree_none.contains("`support_files`"), "{tree_none}");
    }

    /// Records every event's fields, typed values formatted.
    #[derive(Clone, Default)]
    struct Events(
        std::sync::Arc<std::sync::Mutex<Vec<std::collections::BTreeMap<String, String>>>>,
    );

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Events {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct V(std::collections::BTreeMap<String, String>);
            impl tracing::field::Visit for V {
                fn record_str(&mut self, f: &tracing::field::Field, v: &str) {
                    self.0.insert(f.name().to_string(), v.to_string());
                }
                fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                    self.0.insert(f.name().to_string(), format!("{v:?}"));
                }
            }
            let mut v = V(std::collections::BTreeMap::new());
            v.0.insert("level".to_string(), event.metadata().level().to_string());
            event.record(&mut v);
            self.0.lock().expect("events").push(v.0);
        }
    }

    /// D33: a probe run carries a stable `reason` and, for host, its regime;
    /// one `debug` event per resolved toolchain names toolchain, shape,
    /// goroot and source.
    #[test]
    fn toolchain_events_name_the_reason() {
        use tracing_subscriber::layer::SubscriberExt as _;
        let events = Events::default();
        let subscriber = tracing_subscriber::registry().with(events.clone());
        tracing::subscriber::with_default(subscriber, || {
            toolchain_probe_event(
                "//@heph/go/probe:goroot",
                "//@heph/go/toolchain/host:go",
                ToolchainEventReason::ProbeCacheMiss,
                Some(HostRegime::of(None)),
            );
            toolchain_probe_event(
                "//@heph/go/toolchain/host:go",
                "//@heph/go/toolchain/host:go",
                ToolchainEventReason::PerRequestHost,
                Some(HostRegime::RunnerFingerprint),
            );
            toolchain_probe_event("//p:p", TC, ToolchainEventReason::ProbeCacheMiss, None);
            resolve_go_toolchain(
                TC,
                Some("//p:p"),
                Staged::Launcher {
                    go: "/sb/go".into(),
                },
                Some(&crate::plugingo::toolchain_probe::ProbeRecord::Launcher {
                    goroot: "/opt/go".to_string(),
                    goversion: "go1.2".to_string(),
                }),
            )
            .expect("resolve");
            resolve_go_toolchain(
                "//@heph/go/toolchain/1.27.4:go",
                None,
                Staged::Tree {
                    go: "/sb/sdk/bin/go".into(),
                    goroot: "/sb/sdk".into(),
                },
                None,
            )
            .expect("resolve tree");
        });
        let got = events.0.lock().expect("events").clone();
        let field = |i: usize, k: &str| got.get(i).and_then(|e| e.get(k)).cloned();
        assert_eq!(got.len(), 5, "{got:?}");
        assert_eq!(field(0, "reason").as_deref(), Some("probe_cache_miss"));
        assert_eq!(field(0, "regime").as_deref(), Some("host:uncached"));
        assert_eq!(field(1, "reason").as_deref(), Some("per_request_host"));
        assert_eq!(
            field(1, "regime").as_deref(),
            Some("host:runner-fingerprint")
        );
        assert_eq!(field(2, "regime"), None, "no regime outside host mode");
        for (i, shape, goroot, source) in [
            (3, "launcher", "/opt/go", "probe target"),
            (4, "tree", "/sb/sdk", "tree"),
        ] {
            assert_eq!(field(i, "level").as_deref(), Some("DEBUG"));
            assert_eq!(field(i, "shape").as_deref(), Some(shape));
            assert_eq!(field(i, "goroot").as_deref(), Some(goroot));
            assert_eq!(field(i, "source").as_deref(), Some(source));
            assert_eq!(field(i, "reason").as_deref(), Some("consumer_executed"));
            assert!(field(i, "toolchain").is_some());
        }
    }

    /// A runner that exports a caller-ish environment: `GOROOT` (as devenv's
    /// `languages.go` does) and the knobs the probe pins.
    struct ExportingRunner {
        request_id: String,
    }

    #[async_trait]
    impl hexecrunner::RunnerHost for ExportingRunner {
        fn owns(&self, request_id: &str) -> bool {
            request_id == self.request_id
        }
        fn alive(&self) -> bool {
            true
        }
        async fn prepare(
            &self,
            _request_id: &str,
            _addr: &Addr,
            mut rewrite: hexecrunner::SpecRewrite,
            _tty: bool,
            _ctoken: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<hexecrunner::PrepareOutcome> {
            for (k, v) in [
                ("GOROOT", "/exported"),
                ("GOTOOLCHAIN", "auto"),
                ("GOENV", "/home/u/.config/go/env"),
                ("GOWORK", "/w/go.work"),
            ] {
                rewrite.env.insert(0, (k.into(), v.into()));
            }
            Ok(hexecrunner::PrepareOutcome {
                rewrite,
                supplies_environment: true,
            })
        }
    }

    /// D15, D30: the probe sees `GOROOT` unset, `GOTOOLCHAIN=local`,
    /// `GOWORK=off`, `GOENV=off`, in the given directory, with no runner and
    /// under one that exports all four.
    #[tokio::test]
    async fn launcher_probe_runs_in_the_fixed_environment() {
        const REQ: &str = "req-fixed-probe-env";
        hexecrunner::install_host(std::sync::Arc::new(ExportingRunner {
            request_id: REQ.to_string(),
        }));
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let rec = dir.path().join("rec");
        let go = dir.path().join("go");
        crate::plugingo::toolchain_probe::tests::script(
            &go,
            &format!(
                "printf '%s|%s|%s|%s|%s\\n' \"${{GOROOT-unset}}\" \"${{GOTOOLCHAIN-unset}}\" \
                 \"${{GOENV-unset}}\" \"${{GOWORK-unset}}\" \"$(pwd -P)\" > '{}'\n\
                 printf '%s\\n' /g go1.2",
                rec.display()
            ),
        );
        let cwd = dir.path().join("sandbox");
        std::fs::create_dir_all(&cwd).expect("cwd");
        let want = format!(
            "unset|local|off|off|{}\n",
            std::fs::canonicalize(&cwd).expect("canon").display()
        );
        let ct = hcore::hasync::StdCancellationToken::new();
        let runner_addr = hmodel::htaddr::parse_addr("//tools/devenv:runner").expect("addr");
        for runner in [
            hexecrunner::RunnerRef::local(),
            hexecrunner::RunnerRef::target(REQ, &runner_addr),
        ] {
            let probed = probe_go_env(&go, &cwd, runner, &ct).await.expect("probe");
            assert_eq!(
                probed,
                ProbedGo {
                    goroot: "/g".to_string(),
                    goversion: "go1.2".to_string()
                }
            );
            assert_eq!(std::fs::read_to_string(&rec).expect("rec"), want);
        }
    }

    #[test]
    fn test_classify_distinguishes_host_target_hermetic() {
        assert_eq!(classify("host"), Toolchain::Host);
        assert_eq!(classify("1.27.0"), Toolchain::Hermetic("1.27.0"));
        assert_eq!(
            classify("//@heph/bin:go"),
            Toolchain::Target("//@heph/bin:go")
        );
        assert_eq!(
            classify("//some/pkg:go"),
            Toolchain::Target("//some/pkg:go")
        );
        // A bare version is never mistaken for a target ref.
        assert!(!is_target_ref("1.27.0"));
        assert!(!is_target_ref("host"));
        assert!(is_target_ref("//@heph/bin:go"));
    }

    #[test]
    fn test_pick_go_binary_prefers_goroot_tree_bin_go() {
        use std::path::PathBuf;
        // hostbin wrapper only → use it.
        assert_eq!(
            pick_go_binary(vec![PathBuf::from("__heph/hostbin/go")]),
            Some(PathBuf::from("__heph/hostbin/go"))
        );
        // Both a wrapper and a full tree → prefer the tree's bin/go.
        assert_eq!(
            pick_go_binary(vec![
                PathBuf::from("ws/wrap/go"),
                PathBuf::from("ws/sdk/go/bin/go"),
            ]),
            Some(PathBuf::from("ws/sdk/go/bin/go"))
        );
        // No candidates → None.
        assert_eq!(pick_go_binary(vec![]), None);
    }

    #[test]
    fn test_staged_goroot_is_versioned() {
        assert_eq!(staged_goroot("1.27.0"), "@heph/go/toolchain/1.27.0/go");
    }

    #[test]
    fn test_toolchain_addr_carries_version_and_host_platform() {
        let addr = toolchain_addr("1.27.0");
        assert_eq!(addr.package.as_str(), "@heph/go/toolchain/1.27.0");
        assert_eq!(addr.name, TOOLCHAIN_NAME);
        assert!(addr.args.contains_key("os"));
        assert!(addr.args.contains_key("arch"));
    }

    fn out_group<'a>(spec: &'a TargetSpec, group: &str) -> Vec<&'a str> {
        let out = match spec.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!("out must be a map"),
        };
        match out.get(group).unwrap() {
            Value::List(v) => v
                .iter()
                .map(|e| match e {
                    Value::String(s) => s.as_str(),
                    _ => panic!("group entry must be a string"),
                })
                .collect(),
            _ => panic!("group {group} must be a list"),
        }
    }

    async fn parse_toolchain(spec: TargetSpec) -> TargetDef {
        GoToolchainDriver
            .parse(
                ParseRequest {
                    request_id: "t".to_string(),
                    target_spec: Arc::new(spec),
                },
                &hcore::hasync::StdCancellationToken::new(),
            )
            .await
            .expect("parse")
            .target_def
    }

    fn content_str(p: &Path) -> String {
        match &p.content {
            Content::FilePath(f) => f.clone(),
            Content::DirPath(d) => format!("{d}/"),
            other => panic!("unexpected output content {other:?}"),
        }
    }

    /// D2, D7: the pinned SDK's tools are its outputs and the rest of the
    /// GOROOT is `support_files`; api/test/doc/misc are in neither; and the
    /// def hash covers which file is in which half.
    #[tokio::test]
    async fn pinned_sdk_is_tools_and_support_files() {
        let pinned = || {
            build_spec(
                toolchain_addr(DEFAULT_GO_VERSION),
                DEFAULT_GO_VERSION,
                "linux",
                "amd64",
                "deadbeef",
            )
        };
        let spec = pinned();
        assert_eq!(spec.driver, TOOLCHAIN_DRIVER);
        assert_eq!(out_group(&spec, ""), vec!["go/bin/go", "go/bin/gofmt"]);

        let def = parse_toolchain(spec).await;
        let pkg = toolchain_pkg(DEFAULT_GO_VERSION);
        let outs: Vec<String> = def
            .outputs
            .iter()
            .flat_map(|o| o.paths.iter().map(content_str))
            .collect();
        assert_eq!(
            outs,
            vec![format!("{pkg}/go/bin/go"), format!("{pkg}/go/bin/gofmt")]
        );
        let support: Vec<String> = def.support_files.iter().map(content_str).collect();
        assert_eq!(
            support,
            ["go/pkg/", "go/lib/", "go/src/", "go/go.env", "go/VERSION"]
                .iter()
                .map(|p| format!("{pkg}/{p}"))
                .collect::<Vec<_>>()
        );
        for unused in ["go/api", "go/test", "go/doc", "go/misc"] {
            assert!(
                !outs.iter().chain(&support).any(|p| p.contains(unused)),
                "the SDK must not collect unused {unused}"
            );
        }

        // Moving one file across the partition moves the def hash.
        let mut moved = pinned();
        moved.config.insert(
            "out".to_string(),
            Value::Map(HashMap::from([(
                String::new(),
                Value::List(vec![Value::String("go/bin/go".to_string())]),
            )])),
        );
        moved.config.insert(
            "support_files".to_string(),
            Value::List(
                ["bin/gofmt", "pkg/", "lib/", "src/", "go.env", "VERSION"]
                    .iter()
                    .map(|p| Value::String(format!("go/{p}")))
                    .collect(),
            ),
        );
        assert_ne!(def.hash, parse_toolchain(moved).await.hash);
        assert_eq!(def.hash, parse_toolchain(pinned()).await.hash, "stable");
    }

    #[test]
    fn test_build_spec_embeds_version_and_checksum() {
        let spec = build_spec(
            toolchain_addr("1.27.0"),
            "1.27.0",
            "darwin",
            "arm64",
            "abc123",
        );
        assert!(matches!(
            spec.config.get("version"),
            Some(Value::String(s)) if s == "1.27.0"
        ));
        assert!(matches!(
            spec.config.get("sha256"),
            Some(Value::String(s)) if s == "abc123"
        ));
    }

    /// A gzipped tar holding just `go/bin/go`, and its sha256.
    fn fake_sdk_tarball() -> (Vec<u8>, String) {
        use sha2::Digest as _;
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let data = b"#!/bin/sh\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, "go/bin/go", &data[..])
            .expect("append");
        let bytes = tar.into_inner().expect("tar").finish().expect("gz");
        let sha = hex::encode(sha2::Sha256::digest(&bytes));
        (bytes, sha)
    }

    /// Serve `body` once on a local port and return its URL.
    fn serve_once(body: Vec<u8>) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).expect("read request");
            assert!(n > 0, "empty request");
            write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            )
            .expect("write headers");
            s.write_all(&body).expect("write body");
        });
        format!("http://{addr}/go.tar.gz")
    }

    /// The tarball streams to disk (not memory), is extracted once verified,
    /// and is gone afterwards so it can't linger in the sandbox.
    #[test]
    fn test_download_verify_extract_streams_through_a_removed_tarball() {
        let (bytes, sha) = fake_sdk_tarball();
        let url = serve_once(bytes);
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let tarball = dir.path().join("go-sdk.tar.gz");
        let dest = dir.path().join("pkg");

        download_verify_extract(&url, &sha, "1.27.0", &tarball, &dest).expect("provision");

        assert!(dest.join("go/bin/go").exists());
        assert!(!tarball.exists(), "the tarball must be removed");
    }

    /// A checksum mismatch unpacks nothing, and still removes the tarball.
    #[test]
    fn test_download_verify_extract_mismatch_extracts_nothing() {
        let (bytes, _) = fake_sdk_tarball();
        let url = serve_once(bytes);
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let tarball = dir.path().join("go-sdk.tar.gz");
        let dest = dir.path().join("pkg");

        let err = download_verify_extract(&url, "00", "1.27.0", &tarball, &dest)
            .expect_err("mismatch must fail");

        assert!(format!("{err:#}").contains("checksum mismatch"), "{err:#}");
        assert!(
            !dest.exists(),
            "nothing may be unpacked from an unverified tarball"
        );
        assert!(!tarball.exists(), "the tarball must be removed");
    }

    /// The base env `go list` and `go tool compile` share: exactly these keys,
    /// with `CGO_ENABLED` pinned per platform and race, and no host `PATH`.
    #[test]
    fn go_tool_env_is_the_pinned_base() {
        let env = |goos: &str, race: bool, goexperiment: &[String]| {
            let mut kv: Vec<(String, String)> = go_tool_env(
                goos,
                "amd64",
                race,
                goexperiment,
                std::path::Path::new("/goroot"),
                std::path::Path::new("/gocache"),
            )
            .into_iter()
            .collect();
            kv.sort();
            kv
        };
        let pairs = |kv: &[(&str, &str)]| -> Vec<(String, String)> {
            kv.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        assert_eq!(
            env("linux", false, &[]),
            pairs(&[
                ("CGO_ENABLED", "0"),
                ("GOARCH", "amd64"),
                ("GOCACHE", "/gocache"),
                ("GOENV", "off"),
                ("GOOS", "linux"),
                ("GOROOT", "/goroot"),
                ("GOTOOLCHAIN", "local"),
                ("GOWORK", "off"),
            ])
        );
        let racy = env(
            "linux",
            true,
            &["loopvar".to_string(), "rangefunc".to_string()],
        );
        assert!(racy.contains(&("CGO_ENABLED".to_string(), "1".to_string())));
        assert!(racy.contains(&("GOEXPERIMENT".to_string(), "loopvar,rangefunc".to_string())));
        assert!(
            env("darwin", true, &[]).contains(&("CGO_ENABLED".to_string(), "0".to_string())),
            "a darwin race build does not need cgo"
        );
    }
}
