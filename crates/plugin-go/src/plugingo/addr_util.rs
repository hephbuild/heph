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

/// Whether `addr` is a std package's lib, as [`encode_stdlib`] encodes it.
pub fn is_stdlib(addr: &Addr) -> bool {
    addr.package.as_str().starts_with(STD_PREFIX)
}

/// A lib's output group holding its link archive: object code, plus the
/// export data when the compile is not split. Every lib has it, std included.
pub const LIB_ARCHIVE_GROUP: &str = "a";

/// A compiled lib's output group holding its export data alone (`<pkg>.x`,
/// `go tool compile -o`, with the object code in [`LIB_ARCHIVE_GROUP`] through
/// `-linkobj`). Std's archives come from `go install std` and have none.
pub const LIB_EXPORT_GROUP: &str = "export";

/// What a consumer reads from a lib it depends on (go-early-export I4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibUse {
    /// A compile or a lint: type information only. A non-std lib's export
    /// data, and std's archive, since std has no export-only group.
    Types,
    /// A link: object code, so every lib's archive.
    Link,
}

/// The dep ref a consumer that reads `lib` for `use_` names it by. Always
/// qualified with the group it reads, never the bare address: a compile that
/// read a whole lib would be keyed on its object code too, and wait for it.
pub fn lib_dep_ref(lib: &Addr, use_: LibUse) -> String {
    let group = match use_ {
        LibUse::Types if !is_stdlib(lib) => LIB_EXPORT_GROUP,
        LibUse::Types | LibUse::Link => LIB_ARCHIVE_GROUP,
    };
    format!("{}|{group}", lib.format())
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

/// Env vars to pass through (at runtime, unhashed) so a non-hermetic toolchain
/// works inside the sandbox: `PATH`, plus the Go/module cache and proxy knobs
/// `go` consults. Passed for both the host toolchain and a target-ref toolchain
/// (`//pkg:go`): the staged `go` still resolves thirdparty modules through the
/// host module cache/proxy, and a hostbin/nix wrapper may consult `PATH`/`HOME`.
/// Empty for a hermetic toolchain (reads nothing from the host). Insert the
/// names under the exec `runtime_pass_env` config key.
///
/// Never `GOFLAGS` (D20): it carries `-tags=…`, `-mod=…` and the like, which
/// change what `go` builds while reaching no key.
pub fn go_host_runtime_pass_env(go_version: &str) -> Vec<String> {
    use crate::plugingo::toolchain::{is_host, is_target_ref};
    if is_host(go_version) || is_target_ref(go_version) {
        [
            "PATH",
            "HOME",
            "GOPATH",
            "GOMODCACHE",
            "GOPROXY",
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

/// Shell prelude for a `bash` target that takes the toolchain in `tools` under
/// [`toolchain::TOOLCHAIN_TOOL_GROUP`] ("Finding `go` and GOROOT"): one rule
/// for every `gotool` mode.
///
/// `go` is the one on `PATH`: the exec driver puts every tool file on the
/// target's `PATH` by its file name, ahead of anything else, so a toolchain
/// that stages several files (`go` and `gofmt`; O4) needs no pick. Per-file
/// staging makes that `go` resolve into the staged tree. `GOROOT` is what it
/// reports in the probe environment ([`go_probe_env_shell`]): for a tree,
/// go's own `../..` rule on its in-tree file; for a launcher, the install the
/// launcher runs. A sandbox-local `GOCACHE` keeps the build cache off the host.
///
/// The `go` on `PATH` must be one of the files the toolchain staged (an entry
/// of `$TOOL_GO`). When none of them is named `go`, `PATH` would fall through
/// to whatever `go` comes later on it — the host's, when the host `PATH` is
/// passed through — so the prelude fails instead. The two are compared as
/// strings: the exec driver writes each `$TOOL_GO` entry as
/// `<sandbox>/bin/<file name>` and puts that same `<sandbox>/bin` on `PATH`,
/// so `command -v` spells a staged `go` exactly as `$TOOL_GO` does
/// (`staged_toolchain.rs` in `plugingo-e2e` checks they agree).
///
/// [`toolchain::TOOLCHAIN_TOOL_GROUP`]: crate::plugingo::toolchain::TOOLCHAIN_TOOL_GROUP
/// [`go_probe_env_shell`]: crate::plugingo::toolchain::go_probe_env_shell
pub fn go_run_prelude() -> Vec<String> {
    vec![
        staged_tool_on_path_check("go", "TOOL_GO", "Go toolchain"),
        format!(
            "GOROOT=\"$({} go env GOROOT)\"",
            crate::plugingo::toolchain::go_probe_env_shell()
        ),
        "export GOROOT".to_string(),
        "export GOCACHE=\"$PWD/.heph-gocache\"".to_string(),
    ]
}

/// One shell line failing the script unless `command -v <program>` resolves to
/// one of the space-separated files in `$<tool_var>`, the files the tool group
/// staged. The error names what was found instead, the contract (`what` must
/// output exactly one file named `<program>`) and the doc that states it.
pub(crate) fn staged_tool_on_path_check(program: &str, tool_var: &str, what: &str) -> String {
    format!(
        "heph_found=\"$(command -v {program} || true)\"; \
         case \" ${{{tool_var}-}} \" in *\" $heph_found \"*) [ -n \"$heph_found\" ] ;; *) false ;; esac || \
         {{ echo \"no staged {program} is on PATH (PATH resolves {program} to '$heph_found', \
         which is not one of the files the {what} target staged): the {what} target must output \
         exactly one file named '{program}'; see 'The contract' in docs/GO_MODULES.md\" >&2; exit 1; }}"
    )
}

/// `bash` on the test process's own `PATH`, for a prelude test that runs it
/// under a `PATH` holding only fake tools.
#[cfg(test)]
pub(crate) fn host_bash() -> std::path::PathBuf {
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .map(|d| d.join("bash"))
        .find(|p| p.is_file())
        .expect("bash on PATH")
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

    /// I4: a compile or lint reads a non-std lib's export data and a std
    /// lib's archive; a link reads every archive. Every ref names its group.
    #[test]
    fn lib_dep_ref_selects_by_consumer() {
        let vref = VariantRef::new("host", "");
        let std = encode_stdlib("crypto/sha256", &vref);
        let first = encode_firstparty(Path::new("/ws/lib"), Path::new("/ws"), &vref);
        let third = encode_thirdparty("golang.org/x/sys", "v0.5.0", "unix", "go", &vref);
        // Near misses of the std prefix are not std.
        let near = [
            Addr::new(
                PkgBuf::from("@heph/go/stdlib/fmt"),
                "build_lib".to_string(),
                vref.to_args(),
            ),
            Addr::new(
                PkgBuf::from("go/@heph/go/std/fmt"),
                "build_lib".to_string(),
                vref.to_args(),
            ),
        ];

        assert!(is_stdlib(&std));
        assert_eq!(
            lib_dep_ref(&std, LibUse::Types),
            format!("{}|a", std.format())
        );
        assert_eq!(
            lib_dep_ref(&std, LibUse::Link),
            format!("{}|a", std.format())
        );
        for lib in [&first, &third].into_iter().chain(&near) {
            assert!(!is_stdlib(lib), "{}", lib.format());
            assert_eq!(
                lib_dep_ref(lib, LibUse::Types),
                format!("{}|export", lib.format())
            );
            assert_eq!(
                lib_dep_ref(lib, LibUse::Link),
                format!("{}|a", lib.format())
            );
        }
    }

    #[test]
    fn test_target_ref_passes_host_env() {
        // A target-ref toolchain still consults the host module cache/proxy.
        assert!(go_host_runtime_pass_env("//@heph/bin:go").contains(&"PATH".to_string()));
        assert!(go_host_runtime_pass_env("//@heph/bin:go").contains(&"GOMODCACHE".to_string()));
        // Hermetic passes no host env; host passes the full set.
        assert!(go_host_runtime_pass_env("1.27.0").is_empty());
        assert!(go_host_runtime_pass_env("host").contains(&"PATH".to_string()));
    }

    /// `GOFLAGS` carries `-tags=…`/`-mod=…`, which change what `go` builds
    /// while reaching no key, so no mode passes it through (D20).
    #[test]
    fn host_passthrough_has_no_goflags() {
        for gotool in ["host", "//@heph/bin:go", "1.27.0"] {
            assert!(
                !go_host_runtime_pass_env(gotool).contains(&"GOFLAGS".to_string()),
                "{gotool}"
            );
        }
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
