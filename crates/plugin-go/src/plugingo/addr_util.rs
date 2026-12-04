use crate::plugingo::factors::VariantRef;
use hcore::htvalue::Value;
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const STD_PREFIX: &str = "@heph/go/std/";
const THIRD_PREFIX: &str = "@heph/go/thirdparty/";
// Separator for thirdparty addresses with a non-root base module:
// "{base_pkg}/@heph/go/thirdparty/..." matches this literal inside the address.
const THIRD_SEPARATOR: &str = "/@heph/go/thirdparty/";

#[derive(Debug, PartialEq)]
pub enum GoPackageKind {
    FirstParty {
        module_root: PathBuf,
        module_path: String,
        import_path: String,
        src_dir: PathBuf,
    },
    Stdlib {
        import_path: String,
    },
    ThirdParty {
        module: String,
        version: String,
        subpath: String,
        /// Filesystem path of the go.mod that declares this dependency.
        module_root: PathBuf,
    },
}

/// Maps heph packages to Go packages for one workspace, memoizing both the
/// decode and the `go.mod` lookup it rests on. Owned by the provider, so the
/// memo lives exactly as long as the provider that relies on it, and two
/// providers (or two tests) never share one.
///
/// Both maps are pure functions of the workspace plus filesystem state that is
/// stable for the duration of a build. They are race-tolerant: a concurrent
/// miss computes the same value twice and the first insert wins.
#[derive(Debug)]
pub struct GoPkgResolver {
    workspace_root: PathBuf,
    decoded: Mutex<HashMap<PkgBuf, Option<Arc<GoPackageKind>>>>,
    go_mods: Mutex<HashMap<PathBuf, Option<(PathBuf, String)>>>,
}

impl GoPkgResolver {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            workspace_root,
            decoded: Mutex::default(),
            go_mods: Mutex::default(),
        }
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Decode a heph package address into its Go package kind.
    /// Returns None if the address doesn't correspond to a Go package.
    pub fn decode(&self, pkg: &PkgBuf) -> Option<Arc<GoPackageKind>> {
        if let Some(cached) = self.decoded.lock().get(pkg) {
            return cached.clone();
        }

        let result = self.decode_uncached(pkg).map(Arc::new);

        self.decoded
            .lock()
            .entry(pkg.clone())
            .or_insert_with(|| result.clone())
            .clone()
    }

    fn decode_uncached(&self, pkg: &PkgBuf) -> Option<GoPackageKind> {
        let workspace_root = self.workspace_root.as_path();
        let s = pkg.as_str();

        if let Some(rest) = s.strip_prefix(STD_PREFIX) {
            return Some(GoPackageKind::Stdlib {
                import_path: rest.to_string(),
            });
        }

        // Thirdparty — two formats:
        // 1. "@heph/go/thirdparty/..."          → base_pkg = "" → module_root = workspace_root
        // 2. "{base_pkg}/@heph/go/thirdparty/..." → module_root = workspace_root/base_pkg
        if let Some(rest) = s.strip_prefix(THIRD_PREFIX) {
            let module_root = workspace_root.to_path_buf();
            return parse_thirdparty(rest, module_root);
        }
        if let Some((base_pkg, rest)) = s.split_once(THIRD_SEPARATOR) {
            let module_root = workspace_root.join(base_pkg);
            return parse_thirdparty(rest, module_root);
        }

        // First-party: any dir under a go.mod ancestor is a candidate, even if the
        // dir doesn't exist on disk yet — generated subpackages (codegen output)
        // are materialized inside the `_golist` sandbox by the codegen target wired
        // via `go_codegen_deps`. `find_go_mod` walks parent paths via string ops,
        // so it works on non-existent leaves as long as some ancestor has go.mod.
        //
        // Bound the result to `workspace_root` to avoid picking up an unrelated
        // go.mod above the workspace when no in-workspace go.mod exists.
        //
        // That leniency must not reach another provider's virtual package
        // (`@heph/bin`, …): it is a non-existent dir under the root go.mod too, and
        // existence cannot tell it from a not-yet-generated top-level `genpb/`. What
        // does is that it can never be a Go import path, so the path below the
        // module root must pass Go's import-path rules.
        let src_dir = workspace_root.join(s);
        if let Some((module_root, module_path)) = self.find_go_mod(&src_dir)
            && module_root.starts_with(workspace_root)
        {
            let rel = src_dir
                .strip_prefix(&module_root)
                .expect("src_dir must be under module_root")
                .to_str()?;
            if !rel
                .split('/')
                .filter(|e| !e.is_empty())
                .all(import_path_elem_ok)
            {
                return None;
            }
            let import_path = if rel.is_empty() {
                module_path.clone()
            } else {
                format!("{module_path}/{rel}")
            };
            return Some(GoPackageKind::FirstParty {
                module_root,
                module_path,
                import_path,
                src_dir,
            });
        }

        None
    }

    /// Walk up from `start` looking for go.mod; return (module_root, module_path).
    pub fn find_go_mod(&self, start: &Path) -> Option<(PathBuf, String)> {
        if let Some(cached) = self.go_mods.lock().get(start) {
            return cached.clone();
        }

        let mut visited: Vec<PathBuf> = Vec::new();
        let mut current = start;
        let result = 'walk: loop {
            visited.push(current.to_path_buf());
            let candidate = current.join("go.mod");
            if candidate.exists()
                && let Ok(content) = std::fs::read_to_string(&candidate)
                && let Some(path) = parse_module_path(&content)
            {
                break 'walk Some((current.to_path_buf(), path));
            }
            match current.parent() {
                Some(p) => current = p,
                None => break 'walk None,
            }
        };

        let mut cache = self.go_mods.lock();
        for dir in visited {
            cache.entry(dir).or_insert_with(|| result.clone());
        }

        result
    }
}

/// One element of a Go import path, per `golang.org/x/mod/module`'s
/// `checkElem` for import paths: ASCII letters, digits and `-._~+`, not all
/// dots, and no trailing dot. Its Windows reserved-name rule (`con`, `nul`, …)
/// is left out: Windows is not a supported platform.
fn import_path_elem_ok(elem: &str) -> bool {
    !elem.is_empty()
        && elem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'+'))
        && !elem.bytes().all(|b| b == b'.')
        && !elem.ends_with('.')
}

fn parse_module_path(content: &str) -> Option<String> {
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with("//") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("module") {
            let path = rest.trim().trim_matches('"');
            if !path.is_empty() {
                return Some(path.to_string());
            }
        }
    }
    None
}

fn parse_thirdparty(rest: &str, module_root: PathBuf) -> Option<GoPackageKind> {
    // Format: <module>@<version>/<subpath> or <module>@<version>
    let (module, version_subpath) = rest.rsplit_once('@')?;

    if module.is_empty() {
        return None;
    }

    let (version, subpath) = match version_subpath.split_once('/') {
        Some((v, s)) => (v.to_string(), s.to_string()),
        None => (version_subpath.to_string(), String::new()),
    };

    if version.is_empty() {
        return None;
    }

    Some(GoPackageKind::ThirdParty {
        module: module.to_string(),
        version,
        subpath,
        module_root,
    })
}

/// Encode a stdlib import path as a heph Addr for build_lib.
pub fn encode_stdlib(import_path: &str, vref: &VariantRef) -> Addr {
    Addr::new(
        PkgBuf::from(format!("{}{}", STD_PREFIX, import_path)),
        "build_lib".to_string(),
        vref.to_args(),
    )
}

/// Encode a third-party package as a heph Addr for build_lib.
/// `base_pkg` is the module-root path relative to the workspace root
/// (e.g. "" for a root go.mod, "go" for go/go.mod).
pub fn encode_thirdparty(
    module: &str,
    version: &str,
    subpath: &str,
    base_pkg: &str,
    vref: &VariantRef,
) -> Addr {
    let thirdparty_part = if subpath.is_empty() {
        format!("{}{}@{}", THIRD_PREFIX, module, version)
    } else {
        format!("{}{}@{}/{}", THIRD_PREFIX, module, version, subpath)
    };

    let pkg = if base_pkg.is_empty() {
        thirdparty_part
    } else {
        format!("{}/{}", base_pkg, thirdparty_part)
    };

    Addr::new(PkgBuf::from(pkg), "build_lib".to_string(), vref.to_args())
}

/// Encode the module-root `download` target Addr for a thirdparty module.
///
/// Address format: `[<base_pkg>/]@heph/go/thirdparty/<module>@<version>:download`.
/// The download target is factor-independent (module bytes don't depend on goos/goarch),
/// so `args` is empty. One target per `(base_pkg, module, version)` — shared across
/// every consumer of any package under that module.
pub fn encode_thirdparty_download(module: &str, version: &str, base_pkg: &str) -> Addr {
    let thirdparty_part = format!("{}{}@{}", THIRD_PREFIX, module, version);
    let pkg = if base_pkg.is_empty() {
        thirdparty_part
    } else {
        format!("{}/{}", base_pkg, thirdparty_part)
    };
    Addr::new(PkgBuf::from(pkg), "download".to_string(), BTreeMap::new())
}

/// Encode a first-party package (relative to workspace root) as a heph Addr for build_lib.
pub fn encode_firstparty(src_dir: &Path, workspace_root: &Path, vref: &VariantRef) -> Addr {
    let rel = src_dir.strip_prefix(workspace_root).unwrap_or(src_dir);
    Addr::new(
        PkgBuf::from(rel.to_string_lossy().as_ref()),
        "build_lib".to_string(),
        vref.to_args(),
    )
}

/// Convert an import path to a dep group name.
/// e.g. "github.com/foo/bar" → "lib_github_com_foo_bar"
pub fn import_path_to_dep_group(import_path: &str) -> String {
    let sanitized: String = import_path
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("lib_{}", sanitized)
}

/// Dep group carrying the hermetic Go SDK tree into a build/test sandbox.
/// Unused as an `$SRC_*` reference — the SDK is reached via the deterministic
/// [`toolchain::staged_goroot`] path — but the dep edge is what makes the engine
/// stage the SDK files into the sandbox.
pub const GO_SDK_DEP_GROUP: &str = "gosdk";

/// `(group, value)` dep entry staging the Go toolchain for `go_version` into the
/// sandbox via the `gosdk` group. The dep address depends on the toolchain kind:
/// a hermetic version deps the synthesized `//@heph/go/toolchain/<v>:go`
/// download (staged at the deterministic [`toolchain::staged_goroot`]); a target
/// ref (`//pkg:go`) deps that target verbatim (host `go` via hostbin, a nix-built
/// `go`, …), staged at a path discovered from `$SRC_GOSDK` at runtime. Pair with
/// [`go_sdk_read_only_config`] on `sh`/exec targets.
///
/// Returns `None` for the host toolchain ([`toolchain::HOST`]) — the host `go`
/// is read from the sandbox's `PATH`/`GOROOT`, not staged as a dep.
pub fn go_sdk_dep(go_version: &str) -> Option<(String, Value)> {
    use crate::plugingo::toolchain::{self, Toolchain};
    let addr = match toolchain::classify(go_version) {
        Toolchain::Host => return None,
        Toolchain::Target(t) => t.to_string(),
        Toolchain::Hermetic(v) => toolchain::toolchain_addr(v).format(),
    };
    Some((
        GO_SDK_DEP_GROUP.to_string(),
        Value::List(vec![Value::String(addr)]),
    ))
}

/// `(key, value)` config entry marking the `gosdk` dep group for read-only
/// staging on the `sh`/exec driver: the toolchain is materialized once into the
/// shared stage and exposed to each sandbox via a symlink instead of byte-copied
/// per consumer. Applies to both the hermetic SDK and a target-ref toolchain.
/// `None` for the host toolchain (no SDK dep to mark).
pub fn go_sdk_read_only_config(go_version: &str) -> Option<(String, Value)> {
    if crate::plugingo::toolchain::is_host(go_version) {
        return None;
    }
    Some((
        "read_only_deps".to_string(),
        Value::List(vec![Value::String(GO_SDK_DEP_GROUP.to_string())]),
    ))
}

/// Env vars to pass through (at runtime, unhashed) so a non-hermetic toolchain
/// works inside the sandbox: `PATH`, plus the Go/module cache and proxy knobs
/// `go` consults. Passed for both the host toolchain and a target-ref toolchain
/// (`//pkg:go`): the staged `go` still resolves thirdparty modules through the
/// host module cache/proxy, and a hostbin/nix wrapper may consult `PATH`/`HOME`.
/// Empty for a hermetic toolchain (reads nothing from the host). Insert the
/// names under the exec `runtime_pass_env` config key.
pub fn go_host_runtime_pass_env(go_version: &str) -> Vec<String> {
    use crate::plugingo::toolchain::{is_host, is_target_ref};
    if is_host(go_version) || is_target_ref(go_version) {
        [
            "PATH",
            "HOME",
            "GOPATH",
            "GOMODCACHE",
            "GOPROXY",
            "GOFLAGS",
            "GOPRIVATE",
            "GONOSUMDB",
            "GONOSUMCHECK",
            "GOSUMDB",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    } else {
        Vec::new()
    }
}

/// `(key, value)` entry adding [`go_host_runtime_pass_env`] under the exec
/// `runtime_pass_env` config key, or `None` for a hermetic toolchain.
pub fn go_host_pass_env_config(go_version: &str) -> Option<(String, Value)> {
    let names = go_host_runtime_pass_env(go_version);
    if names.is_empty() {
        return None;
    }
    Some((
        "runtime_pass_env".to_string(),
        Value::List(names.into_iter().map(Value::String).collect()),
    ))
}

/// Dep group of a `bash` link holding every archive its importcfg names.
///
/// One group for all of them, whatever their number. The exec driver exports
/// `$SRC_<GROUP>` and `$LIST_SRC_<GROUP>` for every dep group, so a group per
/// archive made the link's environment grow with its dependency graph: a large
/// binary's reached about 1 MB and `execve` refused it with `E2BIG`.
///
/// The link reads this group's list file (`$LIST_SRC_GOLIBS`), **never**
/// `$SRC_GOLIBS`. The driver still exports that one, every archive's path
/// space-joined, so it does grow with the graph. Past Linux's per-string limit
/// (128 KiB, a few hundred archives) the driver's env filter drops it before
/// the spawn, on every platform alike. A script that read it would work on a
/// small binary and fail as an unbound variable on a large one.
pub const LINK_LIBS_DEP_GROUP: &str = "golibs";

/// What a `bash` link needs to stage and name its archives: the dep groups
/// (every archive in [`LINK_LIBS_DEP_GROUP`], plus the Go SDK from
/// [`go_sdk_dep`]) and the script that writes `$importcfg` from them.
#[derive(Debug)]
pub struct LinkLibs {
    pub deps: BTreeMap<String, Value>,
    pub importcfg_script: Vec<String>,
}

/// Build the archive dep groups and importcfg script of a `bash` link.
///
/// `skip` names an import path left out of both: the binary's main package,
/// which the linker takes as a positional argument rather than through the
/// importcfg.
///
/// The script pairs the n-th import path with the n-th line of
/// `$LIST_SRC_GOLIBS`. That holds because the exec driver lists a group's deps
/// in the order the spec gives them, and every lib target has exactly one
/// output file. Both orders come from the one sorted list built here, and the
/// script fails if the list file has more or fewer lines than there are
/// archives, rather than writing a skewed importcfg.
///
/// The import paths are in the script, which the driver writes to a file once
/// it is long, so their number costs neither argv nor environment.
pub fn link_libs(libs: &[(String, Addr)], skip: Option<&str>, go_version: &str) -> LinkLibs {
    let mut sorted: Vec<&(String, Addr)> = libs
        .iter()
        .filter(|(ip, _)| skip != Some(ip.as_str()))
        .collect();
    sorted.sort_by_key(|(ip, _)| ip.as_str());

    let mut deps = BTreeMap::new();
    if let Some((sdk_group, sdk_val)) = go_sdk_dep(go_version) {
        deps.insert(sdk_group, sdk_val);
    }

    let mut script = vec![
        "importcfg=\"$PWD/importcfg\"".to_string(),
        "> \"$importcfg\"".to_string(),
    ];
    if sorted.is_empty() {
        // No group, so no `$LIST_SRC_GOLIBS` to read: the importcfg stays empty.
        return LinkLibs {
            deps,
            importcfg_script: script,
        };
    }
    deps.insert(
        LINK_LIBS_DEP_GROUP.to_string(),
        Value::List(
            sorted
                .iter()
                .map(|(_, addr)| Value::String(addr.format()))
                .collect(),
        ),
    );

    let mut import_paths = String::new();
    for (ip, _) in &sorted {
        import_paths.push(' ');
        import_paths.push_str(&shell_squote(ip));
    }
    let list = format!("$LIST_SRC_{}", LINK_LIBS_DEP_GROUP.to_uppercase());
    // One element: `--shell`'s `runN` evaluates each element on its own, and a
    // `for` cut from its `done` does not parse.
    script.push(
        [
            format!("exec 3<\"{list}\""),
            format!("for ip in{import_paths}; do"),
            format!(
                "  IFS= read -r archive <&3 || {{ echo \"heph: {list} lists fewer archives \
                 than the link imports (none for $ip)\" >&2; exit 1; }}"
            ),
            "  printf 'packagefile %s=%s\\n' \"$ip\" \"$archive\"".to_string(),
            "done > \"$importcfg\"".to_string(),
            format!(
                "if IFS= read -r archive <&3; then echo \"heph: {list} lists more archives than \
                 the link imports ($archive)\" >&2; exit 1; fi"
            ),
            "exec 3<&-".to_string(),
        ]
        .join("\n"),
    );
    LinkLibs {
        deps,
        importcfg_script: script,
    }
}

/// `s` as one single-quoted shell word.
fn shell_squote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The archive a link spec's importcfg gives each import path, paired the way
/// its script pairs them: the n-th word of `for ip in …` with the n-th address
/// of the [`LINK_LIBS_DEP_GROUP`] group.
#[cfg(test)]
pub(crate) fn link_importcfg_addrs(
    spec: &hplugin::provider::TargetSpec,
) -> BTreeMap<String, String> {
    let strings = |v: &Value| match v {
        Value::List(v) => v
            .iter()
            .map(|x| match x {
                Value::String(s) => s.clone(),
                other => panic!("expected a string, got {other:?}"),
            })
            .collect::<Vec<_>>(),
        other => panic!("expected a list, got {other:?}"),
    };
    let run = strings(spec.config.get("run").expect("run"));
    let ips: Vec<String> = run
        .iter()
        .flat_map(|element| element.lines())
        .find_map(|l| l.strip_prefix("for ip in ")?.strip_suffix("; do"))
        .expect("the importcfg loop")
        .split(' ')
        .map(|w| w.trim_matches('\'').to_string())
        .collect();
    let Some(Value::Map(deps)) = spec.config.get("deps") else {
        panic!("expected a deps map");
    };
    let addrs = strings(deps.get(LINK_LIBS_DEP_GROUP).expect("the golibs group"));
    assert_eq!(ips.len(), addrs.len(), "one archive per import path");
    ips.into_iter().zip(addrs).collect()
}

/// Put the toolchain's sandbox config on a `sh`/exec target that runs `go`:
/// the SDK staged read-only ([`go_sdk_read_only_config`]) and the host env a
/// non-hermetic toolchain needs ([`go_host_pass_env_config`]).
pub fn insert_toolchain_config(config: &mut HashMap<String, Value>, go_version: &str) {
    if let Some((ro_k, ro_v)) = go_sdk_read_only_config(go_version) {
        config.insert(ro_k, ro_v);
    }
    if let Some((pe_k, pe_v)) = go_host_pass_env_config(go_version) {
        config.insert(pe_k, pe_v);
    }
}

/// Put a link's environment on its target: `GOOS`/`GOARCH`/`GOEXPERIMENT` in
/// `runtime_env`, and the CGO/toolchain pins in `env`.
///
/// The pins live in `env` (hashed) so stale archives don't survive cache
/// lookups: pluginexec excludes `runtime_env` from the def hash.
pub fn insert_go_link_config(
    config: &mut HashMap<String, Value>,
    factors: &crate::plugingo::factors::Factors,
) {
    let mut runtime_env = HashMap::from([
        ("GOOS".to_string(), Value::String(factors.goos.clone())),
        ("GOARCH".to_string(), Value::String(factors.goarch.clone())),
    ]);
    if let Some(exp) = factors.goexperiment_env() {
        runtime_env.insert("GOEXPERIMENT".to_string(), Value::String(exp));
    }
    config.insert("runtime_env".to_string(), Value::Map(runtime_env));
    config.insert("env".to_string(), go_build_env_for(factors));
}

/// Prelude pointing `GOROOT` at the Go toolchain for `go_version` and exposing
/// its `go` binary on `PATH` and as `$GO`.
///
/// - Hermetic: `GOROOT` is the staged SDK ([`toolchain::staged_goroot`]) — reads
///   nothing from the host; pair with [`go_sdk_dep`].
/// - Host ([`toolchain::HOST`]): `GOROOT` is resolved in-shell via the host
///   `go env GOROOT` (so `go` must be on the passed-through `PATH`, see
///   [`go_host_runtime_pass_env`]).
/// - Target (`//pkg:go`): the toolchain target's single output is staged via the
///   `gosdk` dep and surfaced as `$SRC_GOSDK`. Auto-detect a full GOROOT tree (a
///   directory, whose `bin/go` we use) vs. a bare `go` binary (a file), then take
///   `GOROOT` from whatever that `go` reports — a relocated tree, a host install,
///   or a `/nix/store` path alike.
pub fn go_goroot_prelude(go_version: &str) -> Vec<String> {
    use crate::plugingo::toolchain::{self, Toolchain};
    match toolchain::classify(go_version) {
        Toolchain::Host => vec![
            // Host `go` from PATH; pin GOROOT to its own report so `go tool`
            // invocations resolve the compiler/linker consistently.
            "export GOROOT=\"$(go env GOROOT)\"".to_string(),
            "export PATH=\"$GOROOT/bin:$PATH\"".to_string(),
            "GO=\"$GOROOT/bin/go\"".to_string(),
        ],
        Toolchain::Target(_) => vec![
            "GO=\"$SRC_GOSDK\"".to_string(),
            // Directory output → a GOROOT tree; file output → the `go` binary.
            "if [ -d \"$GO\" ]; then GO=\"$GO/bin/go\"; fi".to_string(),
            "export GOROOT=\"$(\"$GO\" env GOROOT)\"".to_string(),
            "export PATH=\"$GOROOT/bin:$PATH\"".to_string(),
        ],
        Toolchain::Hermetic(v) => vec![
            format!(
                "export GOROOT=\"$WORKSPACE_ROOT/{}\"",
                toolchain::staged_goroot(v)
            ),
            "export PATH=\"$GOROOT/bin:$PATH\"".to_string(),
            "GO=\"$GOROOT/bin/go\"".to_string(),
        ],
    }
}

/// Shell prelude every Go *compile/link/list* script runs first:
/// [`go_goroot_prelude`] plus a sandbox-local `GOCACHE` so the build cache is
/// neither read from nor written to the host.
///
/// Not for glob/tree-output targets (a `**/*` output would capture the cache dir)
/// — those use [`go_goroot_prelude`] directly.
pub fn go_run_prelude(go_version: &str) -> Vec<String> {
    let mut p = go_goroot_prelude(go_version);
    p.push("export GOCACHE=\"$PWD/.heph-gocache\"".to_string());
    p
}

/// Hashed `env` map shared by Go compile/link targets: pin the toolchain to the
/// (hermetic) local SDK and ignore any workspace `go.work`. GOOS/GOARCH stay in
/// `runtime_env` (the target addr's factor args already key the cache per
/// platform). `CGO_ENABLED` follows the factors — `1` for a race build off
/// darwin, which needs cgo to pull in `runtime/race` (see
/// [`crate::plugingo::factors::cgo_required`]), `0` for everything else.
pub fn go_build_env_for(factors: &crate::plugingo::factors::Factors) -> Value {
    build_env(factors.cgo_enabled_value())
}

fn build_env(cgo_enabled: &str) -> Value {
    Value::Map(HashMap::from([
        (
            "CGO_ENABLED".to_string(),
            Value::String(cgo_enabled.to_string()),
        ),
        (
            "GOTOOLCHAIN".to_string(),
            Value::String("local".to_string()),
        ),
        ("GOWORK".to_string(), Value::String("off".to_string())),
    ]))
}

/// Wrap a list of shell commands into the `run` config value. The exec driver
/// joins list entries with newlines, so one command per element reads back as a
/// single script.
pub fn to_run_value(lines: Vec<String>) -> Value {
    Value::List(lines.into_iter().map(Value::String).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A fresh resolver per call, so no test sees another's memo.
    fn decode_package(pkg: &PkgBuf, workspace_root: &Path) -> Option<Arc<GoPackageKind>> {
        GoPkgResolver::new(workspace_root.to_path_buf()).decode(pkg)
    }

    fn find_go_mod(start: &Path) -> Option<(PathBuf, String)> {
        GoPkgResolver::new(PathBuf::new()).find_go_mod(start)
    }

    fn make_workspace_with_go_mod(module_path: &str) -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("go.mod"),
            format!("module {}\n\ngo 1.21\n", module_path),
        )
        .unwrap();
        dir
    }

    #[test]
    fn test_decode_stdlib() {
        let pkg = PkgBuf::from("@heph/go/std/fmt");
        let ws = Path::new("/tmp");
        let kind = decode_package(&pkg, ws).unwrap();
        assert_eq!(
            *kind,
            GoPackageKind::Stdlib {
                import_path: "fmt".to_string()
            }
        );
    }

    #[test]
    fn test_decode_stdlib_nested() {
        let pkg = PkgBuf::from("@heph/go/std/net/http");
        let ws = Path::new("/tmp");
        let kind = decode_package(&pkg, ws).unwrap();
        assert_eq!(
            *kind,
            GoPackageKind::Stdlib {
                import_path: "net/http".to_string()
            }
        );
    }

    #[test]
    fn test_decode_thirdparty() {
        let pkg = PkgBuf::from("@heph/go/thirdparty/github.com/foo/bar@v1.2.3/pkg");
        let ws = Path::new("/tmp");
        let kind = decode_package(&pkg, ws).unwrap();
        assert_eq!(
            *kind,
            GoPackageKind::ThirdParty {
                module: "github.com/foo/bar".to_string(),
                version: "v1.2.3".to_string(),
                subpath: "pkg".to_string(),
                module_root: PathBuf::from("/tmp"),
            }
        );
    }

    #[test]
    fn test_decode_thirdparty_no_subpath() {
        let pkg = PkgBuf::from("@heph/go/thirdparty/github.com/foo/bar@v1.0.0");
        let ws = Path::new("/tmp");
        let kind = decode_package(&pkg, ws).unwrap();
        assert_eq!(
            *kind,
            GoPackageKind::ThirdParty {
                module: "github.com/foo/bar".to_string(),
                version: "v1.0.0".to_string(),
                subpath: String::new(),
                module_root: PathBuf::from("/tmp"),
            }
        );
    }

    #[test]
    fn test_decode_thirdparty_with_base_pkg() {
        let pkg = PkgBuf::from("go/@heph/go/thirdparty/github.com/foo/bar@v1.2.3/pkg");
        let ws = Path::new("/tmp");
        let kind = decode_package(&pkg, ws).unwrap();
        assert_eq!(
            *kind,
            GoPackageKind::ThirdParty {
                module: "github.com/foo/bar".to_string(),
                version: "v1.2.3".to_string(),
                subpath: "pkg".to_string(),
                module_root: PathBuf::from("/tmp/go"),
            }
        );
    }

    #[test]
    fn test_decode_firstparty() {
        let ws = make_workspace_with_go_mod("example.com/myrepo");
        let pkg_dir = ws.path().join("mylib");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(pkg_dir.join("lib.go"), "package mylib\n").unwrap();

        let pkg = PkgBuf::from("mylib");
        let kind = decode_package(&pkg, ws.path()).unwrap();
        assert!(
            matches!(&*kind, GoPackageKind::FirstParty { import_path, .. } if import_path == "example.com/myrepo/mylib")
        );
    }

    #[test]
    fn test_decode_firstparty_root() {
        let ws = make_workspace_with_go_mod("example.com/myrepo");
        std::fs::write(ws.path().join("main.go"), "package main\n").unwrap();

        // The package is the workspace root itself
        let root_pkg_dir = ws.path().to_path_buf();
        if let Some((_, module_path)) = find_go_mod(&root_pkg_dir) {
            assert_eq!(module_path, "example.com/myrepo");
        }
    }

    #[test]
    fn test_decode_non_go_returns_none() {
        let ws = tempfile::tempdir().unwrap();
        // No go.mod anywhere
        let subdir = ws.path().join("some/pkg");
        std::fs::create_dir_all(&subdir).unwrap();

        let pkg = PkgBuf::from("some/pkg");
        assert!(decode_package(&pkg, ws.path()).is_none());
    }

    #[test]
    fn test_decode_nonexistent_dir_returns_none() {
        let ws = tempfile::tempdir().unwrap();
        let pkg = PkgBuf::from("doesnotexist");
        assert!(decode_package(&pkg, ws.path()).is_none());
    }

    // The memo belongs to one resolver (one provider). A process-wide memo
    // keyed on `(pkg, root)` answered a later provider for the same root with
    // what an earlier one saw, here a "not Go" from before the go.mod existed.
    #[test]
    fn test_resolver_memo_is_not_shared() {
        let ws = tempfile::tempdir().unwrap();
        let pkg = PkgBuf::from("lib");
        let first = GoPkgResolver::new(ws.path().to_path_buf());
        assert!(first.decode(&pkg).is_none());

        std::fs::write(ws.path().join("go.mod"), "module example.com/m\n").unwrap();
        assert!(first.decode(&pkg).is_none(), "a resolver keeps its memo");

        let second = GoPkgResolver::new(ws.path().to_path_buf());
        assert!(
            matches!(
                second.decode(&pkg).as_deref(),
                Some(GoPackageKind::FirstParty { import_path, .. }) if import_path == "example.com/m/lib"
            ),
            "a new resolver must not see another's memo"
        );
    }

    // Regression: a non-existent dir UNDER a workspace go.mod must decode as
    // FirstParty so codegen-generated subpackages (e.g. `some/pkg/gen/deep`
    // produced by a codegen target wired via go_codegen_deps) resolve before
    // the dir exists on disk.
    #[test]
    fn test_decode_nonexistent_dir_under_gomod_returns_firstparty() {
        let ws = make_workspace_with_go_mod("example.com/myrepo");
        let pkg = PkgBuf::from("gen/deep");
        let kind = decode_package(&pkg, ws.path()).expect("must decode as FirstParty");
        assert!(matches!(
            &*kind,
            GoPackageKind::FirstParty { import_path, .. } if import_path == "example.com/myrepo/gen/deep"
        ));
    }

    // Regression: another provider's virtual package (`@heph/bin`, hostbin's)
    // is a non-existent dir under the root go.mod too, but it is not a valid
    // Go import path, so it is never first-party. Claiming it made the Go
    // provider list `//@heph/bin:build_lib`, which a `label(go-build)` query
    // then matched and hostbin failed to run. A non-existent package that *is*
    // a valid import path (a not-yet-generated `genpb/`) still decodes.
    #[test]
    fn test_decode_nonexistent_dir_under_gomod_needs_valid_import_path() {
        let ws = make_workspace_with_go_mod("example.com/myrepo");
        let cases = [
            ("@heph/bin", false),
            ("@other", false),
            ("some/@virtual/pkg", false),
            ("has space/pkg", false),
            ("café", false),
            ("trailing./pkg", false),
            ("a/.../b", false),
            ("tab\tname", false),
            ("genpb", true),
            ("gen/deep", true),
            ("a+b/c~d/e-f_g.h", true),
            (".hidden/pkg", true),
        ];
        for (pkg, ok) in cases {
            assert_eq!(
                decode_package(&PkgBuf::from(pkg), ws.path()).is_some(),
                ok,
                "{pkg:?} decodes as first-party Go: expected {ok}"
            );
        }
    }

    #[test]
    fn test_import_path_elem_ok() {
        for ok in ["a", "A9", "a.b", ".a", "a-b", "a_b", "a~b", "a+b", "v2"] {
            assert!(import_path_elem_ok(ok), "{ok:?} must be accepted");
        }
        for bad in [
            "", ".", "..", "...", "a.", "@a", "a@b", "a b", "é", "a:b", "a\\b",
        ] {
            assert!(!import_path_elem_ok(bad), "{bad:?} must be rejected");
        }
    }

    /// Run `link_libs`' importcfg script under bash, `list` as the golibs list
    /// file. Returns the exit success, the importcfg written and stderr.
    fn run_importcfg_script(script: &[String], list: &str) -> (bool, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let list_path = dir.path().join("golibs.list");
        std::fs::write(&list_path, list).unwrap();
        let out = std::process::Command::new("bash")
            .args(["-u", "-e", "-c", &script.join("\n")])
            .current_dir(dir.path())
            .env_clear()
            .env("LIST_SRC_GOLIBS", &list_path)
            .output()
            .expect("run bash");
        let importcfg = std::fs::read_to_string(dir.path().join("importcfg")).unwrap_or_default();
        (
            out.status.success(),
            importcfg,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// The host toolchain stages no SDK, so `deps` holds only the archives.
    const HOST_GO: &str = crate::plugingo::toolchain::HOST;

    fn lib(pkg: &str) -> Addr {
        Addr::new(
            PkgBuf::from(pkg),
            "build_lib".to_string(),
            Default::default(),
        )
    }

    #[test]
    fn link_libs_pairs_each_import_path_with_its_listed_archive() {
        // Given out of order, with the main package to skip: both the group
        // and the script come out sorted by import path, main left out.
        let libs = vec![
            ("os".to_string(), lib("@heph/go/std/os")),
            ("example.com/cmd".to_string(), lib("cmd")),
            ("fmt".to_string(), lib("@heph/go/std/fmt")),
        ];
        let LinkLibs {
            deps,
            importcfg_script,
        } = link_libs(&libs, Some("example.com/cmd"), HOST_GO);
        assert_eq!(
            deps.get(LINK_LIBS_DEP_GROUP),
            Some(&Value::List(vec![
                Value::String(lib("@heph/go/std/fmt").format()),
                Value::String(lib("@heph/go/std/os").format()),
            ]))
        );

        let (ok, importcfg, stderr) =
            run_importcfg_script(&importcfg_script, "std/fmt/fmt.a\nstd/os/os.a\n");
        assert!(ok, "{stderr}");
        assert_eq!(
            importcfg,
            "packagefile fmt=std/fmt/fmt.a\npackagefile os=std/os/os.a\n"
        );
    }

    /// A list file that does not line up with the import paths — a lib with no
    /// output, or one with two — fails the link rather than writing an
    /// importcfg that pairs a package with another one's archive.
    #[test]
    fn link_libs_refuses_a_list_that_does_not_line_up() {
        let libs = vec![
            ("fmt".to_string(), lib("@heph/go/std/fmt")),
            ("os".to_string(), lib("@heph/go/std/os")),
        ];
        let script = link_libs(&libs, None, HOST_GO).importcfg_script;

        let (ok, _, stderr) = run_importcfg_script(&script, "std/fmt/fmt.a\n");
        assert!(!ok);
        assert!(stderr.contains("lists fewer archives"), "{stderr}");
        assert!(stderr.contains("(none for os)"), "{stderr}");

        let (ok, _, stderr) = run_importcfg_script(&script, "a.a\nb.a\nc.a\n");
        assert!(!ok);
        assert!(stderr.contains("lists more archives"), "{stderr}");
        assert!(stderr.contains("(c.a)"), "{stderr}");
    }

    /// Each element parses on its own, because `--shell`'s `runN` evaluates
    /// the elements one at a time. And none reads `$SRC_GOLIBS`, which grows
    /// with the graph and is dropped once it is large.
    #[test]
    fn link_libs_script_elements_stand_alone_and_skip_src_golibs() {
        let libs = vec![
            ("fmt".to_string(), lib("@heph/go/std/fmt")),
            ("os".to_string(), lib("@heph/go/std/os")),
        ];
        for element in link_libs(&libs, None, HOST_GO).importcfg_script {
            let out = std::process::Command::new("bash")
                .args(["-n", "-c", &element])
                .output()
                .expect("run bash");
            assert!(
                out.status.success(),
                "{element}\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!element.contains("$SRC_GOLIBS"), "{element}");
        }
    }

    #[test]
    fn link_libs_with_no_libs_writes_an_empty_importcfg() {
        let LinkLibs {
            deps,
            importcfg_script,
        } = link_libs(&[], None, HOST_GO);
        assert!(!deps.contains_key(LINK_LIBS_DEP_GROUP));
        // No group means no `$LIST_SRC_GOLIBS`, which `bash -u` would refuse.
        assert!(!importcfg_script.join("\n").contains("LIST_SRC_GOLIBS"));
        let (ok, importcfg, stderr) = run_importcfg_script(&importcfg_script, "");
        assert!(ok, "{stderr}");
        assert_eq!(importcfg, "");
    }

    #[test]
    fn test_import_path_to_dep_group() {
        assert_eq!(import_path_to_dep_group("fmt"), "lib_fmt");
        assert_eq!(
            import_path_to_dep_group("github.com/foo/bar"),
            "lib_github_com_foo_bar"
        );
        assert_eq!(
            import_path_to_dep_group("golang.org/x/net"),
            "lib_golang_org_x_net"
        );
        assert_eq!(
            import_path_to_dep_group("github.com/foo-bar/baz"),
            "lib_github_com_foo_bar_baz"
        );
    }

    #[test]
    fn test_go_sdk_dep_per_toolchain_kind() {
        // Host: no SDK dep.
        assert!(go_sdk_dep("host").is_none());
        // Hermetic: deps the synthesized toolchain download target.
        let (group, val) = go_sdk_dep("1.27.0").expect("hermetic deps SDK");
        assert_eq!(group, GO_SDK_DEP_GROUP);
        match val {
            Value::List(v) => match &v[0] {
                Value::String(s) => assert!(s.contains("@heph/go/toolchain/1.27.0")),
                _ => panic!("addr must be a string"),
            },
            _ => panic!("dep value must be a list"),
        }
        // Target ref: deps that target verbatim.
        let (group, val) = go_sdk_dep("//@heph/bin:go").expect("target deps SDK");
        assert_eq!(group, GO_SDK_DEP_GROUP);
        match val {
            Value::List(v) => assert_eq!(v, vec![Value::String("//@heph/bin:go".to_string())]),
            _ => panic!("dep value must be a list"),
        }
    }

    #[test]
    fn test_target_ref_passes_host_env_and_marks_read_only() {
        // A target-ref toolchain still consults the host module cache/proxy and
        // is staged read-only like the hermetic SDK.
        assert!(go_host_runtime_pass_env("//@heph/bin:go").contains(&"PATH".to_string()));
        assert!(go_host_runtime_pass_env("//@heph/bin:go").contains(&"GOMODCACHE".to_string()));
        assert!(go_sdk_read_only_config("//@heph/bin:go").is_some());
        // Hermetic passes no host env; host passes the full set.
        assert!(go_host_runtime_pass_env("1.27.0").is_empty());
        assert!(go_host_runtime_pass_env("host").contains(&"PATH".to_string()));
    }

    #[test]
    fn test_goroot_prelude_target_auto_detects_via_src_gosdk() {
        let p = go_goroot_prelude("//some/pkg:go").join("\n");
        // Resolves the toolchain from the staged `gosdk` dep, auto-detecting a
        // directory (GOROOT tree) vs. a bare `go` binary, and derives GOROOT from
        // the binary itself.
        assert!(p.contains("$SRC_GOSDK"), "must read the staged dep: {p}");
        assert!(p.contains("if [ -d"), "must auto-detect dir vs file: {p}");
        assert!(p.contains("env GOROOT"), "must derive GOROOT: {p}");
        // Hermetic instead points at the deterministic staged path.
        let h = go_goroot_prelude("1.27.0").join("\n");
        assert!(h.contains("$WORKSPACE_ROOT/@heph/go/toolchain/1.27.0/go"));
        assert!(!h.contains("$SRC_GOSDK"));
    }

    #[test]
    fn test_encode_stdlib() {
        let vref = VariantRef::new("dev", "");
        let addr = encode_stdlib("fmt", &vref);
        assert_eq!(addr.package.as_str(), "@heph/go/std/fmt");
        assert_eq!(addr.name, "build_lib");
    }

    #[test]
    fn test_encode_thirdparty_with_subpath() {
        let vref = VariantRef::new("dev", "");
        let addr = encode_thirdparty("github.com/foo/bar", "v1.2.3", "pkg", "", &vref);
        assert_eq!(
            addr.package.as_str(),
            "@heph/go/thirdparty/github.com/foo/bar@v1.2.3/pkg"
        );
    }

    #[test]
    fn test_encode_thirdparty_no_subpath() {
        let vref = VariantRef::new("dev", "");
        let addr = encode_thirdparty("github.com/foo/bar", "v1.0.0", "", "", &vref);
        assert_eq!(
            addr.package.as_str(),
            "@heph/go/thirdparty/github.com/foo/bar@v1.0.0"
        );
    }

    #[test]
    fn test_encode_thirdparty_with_base_pkg() {
        let vref = VariantRef::new("dev", "");
        let addr = encode_thirdparty("github.com/foo/bar", "v1.2.3", "pkg", "go", &vref);
        assert_eq!(
            addr.package.as_str(),
            "go/@heph/go/thirdparty/github.com/foo/bar@v1.2.3/pkg"
        );
    }

    #[test]
    fn test_encode_thirdparty_download_root_base() {
        let addr = encode_thirdparty_download("github.com/foo/bar", "v1.2.3", "");
        assert_eq!(
            addr.package.as_str(),
            "@heph/go/thirdparty/github.com/foo/bar@v1.2.3"
        );
        assert_eq!(addr.name, "download");
        assert!(addr.args.is_empty(), "download addr must be factor-less");
    }

    #[test]
    fn test_encode_thirdparty_download_with_base_pkg() {
        let addr = encode_thirdparty_download("github.com/foo/bar", "v1.2.3", "go");
        assert_eq!(
            addr.package.as_str(),
            "go/@heph/go/thirdparty/github.com/foo/bar@v1.2.3"
        );
        assert_eq!(addr.name, "download");
    }

    #[test]
    fn test_encode_thirdparty_download_decodes_as_module_root() {
        let addr = encode_thirdparty_download("k8s.io/apimachinery", "v0.32.1", "go");
        let ws = Path::new("/workspace");
        let kind = decode_package(&addr.package, ws).unwrap();
        assert_eq!(
            *kind,
            GoPackageKind::ThirdParty {
                module: "k8s.io/apimachinery".to_string(),
                version: "v0.32.1".to_string(),
                subpath: String::new(),
                module_root: PathBuf::from("/workspace/go"),
            }
        );
    }

    #[test]
    fn test_encode_thirdparty_roundtrip_with_base_pkg() {
        let vref = VariantRef::new("dev", "");
        let addr = encode_thirdparty(
            "k8s.io/apimachinery",
            "v0.32.1",
            "pkg/util/sets",
            "go",
            &vref,
        );
        let ws = Path::new("/workspace");
        let kind = decode_package(&addr.package, ws).unwrap();
        assert_eq!(
            *kind,
            GoPackageKind::ThirdParty {
                module: "k8s.io/apimachinery".to_string(),
                version: "v0.32.1".to_string(),
                subpath: "pkg/util/sets".to_string(),
                module_root: PathBuf::from("/workspace/go"),
            }
        );
    }

    #[test]
    fn test_encode_firstparty() {
        let ws = tempfile::tempdir().unwrap();
        let src = ws.path().join("mylib");
        std::fs::create_dir_all(&src).unwrap();
        let vref = VariantRef::new("dev", "");
        let addr = encode_firstparty(&src, ws.path(), &vref);
        assert_eq!(addr.package.as_str(), "mylib");
        assert_eq!(addr.name, "build_lib");
        assert_eq!(addr.args.get("v").map(|s| s.as_str()), Some("dev"));
        assert_eq!(addr.args.get("vp").map(|s| s.as_str()), Some(""));
    }

    #[test]
    fn test_parse_module_path_basic() {
        let content = "module github.com/foo/bar\n\ngo 1.21\n";
        assert_eq!(
            parse_module_path(content),
            Some("github.com/foo/bar".to_string())
        );
    }

    #[test]
    fn test_parse_module_path_with_comment() {
        let content = "// some comment\nmodule example.com/test\n";
        assert_eq!(
            parse_module_path(content),
            Some("example.com/test".to_string())
        );
    }
}
