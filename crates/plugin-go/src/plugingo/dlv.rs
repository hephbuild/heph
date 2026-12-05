//! The delve `test_debug`/`xtest_debug` run their test binary under.
//!
//! `//@heph/go/dlv/<version>:dlv` is a target this provider synthesizes
//! ([`build_spec`]): it builds `github.com/go-delve/delve/cmd/dlv` from a pinned
//! module graph (the `go.mod`/`go.sum` under `dlv/`, embedded here) with the
//! workspace's Go toolchain. Never the host's `dlv`, never `@latest`: the
//! version is [`DLV_VERSION`] and `go.sum` pins every module, so a fetch can
//! only produce these bytes or fail.
//!
//! The companions name it only through `${src://…}`, so delve is built when
//! someone debugs, not by `test`, `test_run`, a listing or a query. Like the
//! toolchain target it is internal: no package listing returns it.
//!
//! The embedded `go.mod` says `go 1.25.0`, delve's own minimum (the highest
//! `go` line in its module graph), not the workspace's Go version. The build
//! runs under `GOTOOLCHAIN=local`, so it needs a workspace toolchain of Go
//! 1.25.0 or newer: an older one fails rather than fetching a newer one.
//!
//! On darwin delve debugs through Xcode's `debugserver` at run time, which
//! [`DEBUGSERVER_LAUNCHER`] finds. It builds without cgo all the same.
//!
//! To move the pin: generate a module that imports `cmd/dlv` (a `tools.go` as in
//! [`TOOLS_GO`]), `go get github.com/go-delve/delve@<version>`, `go mod tidy`,
//! set its `go` line to the highest `go` line in the graph, copy `go.mod` and
//! `go.sum` over `dlv/go.mod.pin` and `dlv/go.sum.pin`, and bump
//! [`DLV_VERSION`] and [`DLV_ADDR`]. The `.pin` suffix keeps a Go walker over
//! this repository from taking the directory for a module.

use crate::plugingo::addr_util::{
    go_run_prelude, go_sdk_dep, insert_toolchain_config, to_run_value,
};
use crate::plugingo::factors::{current_goarch, current_goos};
use crate::plugingo::module_fetch::FETCH_ACCESS_ENV;
use hcore::htvalue::Value;
use hmodel::htaddr::Addr;
use hplugin::provider::TargetSpec;
use std::collections::HashMap;

/// Base provider package of the delve target: `{DLV_PKG_PREFIX}/<version>`.
pub const DLV_PKG_PREFIX: &str = "@heph/go/dlv";
/// Target (and output file) name of the delve binary.
pub const DLV_NAME: &str = "dlv";
/// The delve release the embedded module graph pins.
pub const DLV_VERSION: &str = "v1.27.2";
/// `//{DLV_PKG_PREFIX}/{DLV_VERSION}:{DLV_NAME}`, the address the debug
/// companions name. A literal so it can be a `const`; a test holds it to the
/// parts above.
pub const DLV_ADDR: &str = "//@heph/go/dlv/v1.27.2:dlv";

/// The OS a debug entrypoint runs delve on: the host this plugin was built
/// for, since an entrypoint runs in the caller's world.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DebugHost {
    /// The pinned delve is enough.
    Linux,
    /// delve needs Apple's signed `debugserver`, a host tool heph does not
    /// pin (D18): [`DEBUGSERVER_LAUNCHER`] finds it.
    MacOs,
}

impl DebugHost {
    /// The host this plugin was built for.
    pub(crate) const CURRENT: Self = if cfg!(target_os = "macos") {
        Self::MacOs
    } else {
        Self::Linux
    };

    /// The words that start delve on this host, before delve's own argv:
    /// none on Linux, [`DEBUGSERVER_LAUNCHER`] under `/bin/sh` on macOS.
    pub(crate) fn launcher(self) -> &'static [&'static str] {
        match self {
            Self::Linux => &[],
            Self::MacOs => &["/bin/sh", "-c", DEBUGSERVER_LAUNCHER, "sh"],
        }
    }
}

/// On macOS, runs its arguments (delve's argv) with `DELVE_DEBUGSERVER_PATH`
/// set to the host's Apple `debugserver`, resolved when the entrypoint runs.
///
/// Only Apple's signed `debugserver` may attach to a process. delve looks for
/// one under `xcode-select -p`, which honours `DEVELOPER_DIR`; a devenv (nix)
/// shell sets that to its Apple SDK, so delve falls back to nix's
/// `lldb-server`, which crashes ("trace/BPT trap"). An entrypoint's `env` can
/// set a variable but not remove one, so the launcher asks `xcode-select`
/// with `DEVELOPER_DIR` removed (the selected Xcode or Command Line Tools),
/// then tries the Command Line Tools' fixed path, and hands delve the first
/// `debugserver` it finds. `DEVELOPER_DIR` itself stays as it was, for delve
/// and the test binary alike. A `DELVE_DEBUGSERVER_PATH` the caller already
/// set wins, as it does in delve. With no `debugserver`, the run fails with
/// D18's message instead of reaching `lldb-server`.
///
/// POSIX sh, absolute paths only, no `${`: the engine reads `${…}` in a
/// deferrable field as a reference.
pub(crate) const DEBUGSERVER_LAUNCHER: &str = r#"if [ -z "$DELVE_DEBUGSERVER_PATH" ]; then
  l=LLDB.framework/Versions/A/Resources/debugserver
  s=$(unset DEVELOPER_DIR; /usr/bin/xcode-select -p 2>/dev/null) || s=
  for d in "$s" /Library/Developer/CommandLineTools; do
    [ -n "$d" ] || continue
    for p in "$d/../SharedFrameworks/$l" "$d/Library/PrivateFrameworks/$l"; do
      if [ -x "$p" ]; then
        DELVE_DEBUGSERVER_PATH=$p
        export DELVE_DEBUGSERVER_PATH
        break 2
      fi
    done
  done
  if [ -z "$DELVE_DEBUGSERVER_PATH" ]; then
    echo 'heph: delve needs the debugserver from Xcode on macOS, and none was found: install the Xcode Command Line Tools (`xcode-select --install`)' >&2
    exit 1
  fi
fi
exec "$@""#;

/// The package `go build` builds.
const DLV_MAIN_PKG: &str = "github.com/go-delve/delve/cmd/dlv";

/// The pinned module: `require github.com/go-delve/delve <DLV_VERSION>` and
/// every indirect requirement.
const GO_MOD: &str = include_str!("dlv/go.mod.pin");
/// Every module's sum: what makes the fetch unable to change the bytes.
const GO_SUM: &str = include_str!("dlv/go.sum.pin");
/// Keeps `cmd/dlv` imported, so `go mod tidy` keeps its graph when the pin is
/// regenerated. Excluded from the build by its tag.
const TOOLS_GO: &str =
    "//go:build tools\n\npackage tools\n\nimport _ \"github.com/go-delve/delve/cmd/dlv\"\n";

/// The delve version a package path names, or `None` if `pkg` is not a delve
/// package. Rejects the bare prefix and nested paths.
pub fn version_from_pkg(pkg: &str) -> Option<&str> {
    let rest = pkg.strip_prefix(DLV_PKG_PREFIX)?.strip_prefix('/')?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    Some(rest)
}

/// The command writing `content` to `file`: one `printf` line, each of the
/// content's lines a single-quoted argument, so the run holds no heredoc and
/// no line of the file reaches the shell unquoted.
fn write_file_cmd(file: &str, content: &str) -> String {
    let args: Vec<String> = content
        .lines()
        .map(|line| format!("'{}'", line.replace('\'', r"'\''")))
        .collect();
    format!("printf '%s\\n' {} > {file}", args.join(" "))
}

/// The delve target for `addr`, built with the `go_version` toolchain.
///
/// Hashed: the run (and so the pinned `go.mod`/`go.sum`), the toolchain dep,
/// and an `env` holding the host `GOOS`/`GOARCH` (the binary runs on the host,
/// so a cache entry never crosses platforms) and the pins `CGO_ENABLED=0`,
/// `GOTOOLCHAIN=local`, `GOWORK=off`, `GOFLAGS=-mod=readonly`, `GOENV=off`
/// (`go env -w` could otherwise add a `GOFLAGS` or `GOEXPERIMENT` no hash sees).
/// The module fetch reads the host's [`FETCH_ACCESS_ENV`] at run time,
/// unhashed: `go.sum` pins every module, so where it is fetched from cannot
/// change the bytes. No `env` name is passed through from the host. The module
/// and build caches are sandbox-local.
pub fn build_spec(addr: Addr, go_version: &str) -> TargetSpec {
    let mut run = go_run_prelude(go_version);
    run.extend([
        // `-modcacherw` leaves the sandbox-local module cache removable.
        "export GOMODCACHE=\"$PWD/.heph-gomodcache\"".to_string(),
        write_file_cmd("go.mod", GO_MOD),
        write_file_cmd("go.sum", GO_SUM),
        write_file_cmd("tools.go", TOOLS_GO),
        format!("\"$GO\" build -trimpath -mod=readonly -modcacherw -o {DLV_NAME} {DLV_MAIN_PKG}"),
    ]);

    let mut deps: HashMap<String, Value> = HashMap::new();
    if let Some((sdk_group, sdk_val)) = go_sdk_dep(go_version) {
        deps.insert(sdk_group, sdk_val);
    }

    let mut config: HashMap<String, Value> = HashMap::new();
    config.insert("run".to_string(), to_run_value(run));
    config.insert("deps".to_string(), Value::Map(deps));
    insert_toolchain_config(&mut config, go_version);
    config.insert(
        "out".to_string(),
        Value::Map(HashMap::from([(
            DLV_NAME.to_string(),
            Value::List(vec![Value::String(DLV_NAME.to_string())]),
        )])),
    );
    let env = [
        ("GOOS", current_goos()),
        ("GOARCH", current_goarch()),
        ("CGO_ENABLED", "0".to_string()),
        ("GOTOOLCHAIN", "local".to_string()),
        ("GOWORK", "off".to_string()),
        ("GOFLAGS", "-mod=readonly".to_string()),
        ("GOENV", "off".to_string()),
    ];
    merge_fetch_pass_env(&mut config, env.iter().map(|(k, _)| *k));
    config.insert(
        "env".to_string(),
        Value::Map(
            env.into_iter()
                .map(|(k, v)| (k.to_string(), Value::String(v)))
                .collect(),
        ),
    );

    TargetSpec {
        addr,
        driver: "bash".to_string(),
        config,
        labels: vec!["go-dlv".to_string()],
        ..Default::default()
    }
}

/// Add [`FETCH_ACCESS_ENV`] to the `runtime_pass_env` a non-hermetic toolchain
/// may already have put on `config`, then drop every name in `hashed`, the
/// spec's `env` keys: the exec driver applies a passed-through name after
/// `env`, so the host's value (a `GOFLAGS` of `-tags=…`, a `GOOS`) would
/// replace the hashed one with a value no hash sees.
fn merge_fetch_pass_env<'a>(
    config: &mut HashMap<String, Value>,
    hashed: impl Iterator<Item = &'a str> + Clone,
) {
    let mut names: Vec<Value> = match config.remove("runtime_pass_env") {
        Some(Value::List(names)) => names,
        _ => Vec::new(),
    };
    for name in FETCH_ACCESS_ENV {
        let name = Value::String((*name).to_string());
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names.retain(|name| !matches!(name, Value::String(n) if hashed.clone().any(|h| h == n)));
    config.insert("runtime_pass_env".to_string(), Value::List(names));
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmodel::htpkg::PkgBuf;

    fn addr() -> Addr {
        Addr::new(
            PkgBuf::from(format!("{DLV_PKG_PREFIX}/{DLV_VERSION}")),
            DLV_NAME.to_string(),
            Default::default(),
        )
    }

    fn run_text(spec: &TargetSpec) -> String {
        match spec.config.get("run") {
            Some(Value::List(lines)) => lines
                .iter()
                .map(|l| match l {
                    Value::String(s) => s.as_str(),
                    other => panic!("run line is not a string: {other:?}"),
                })
                .collect::<Vec<_>>()
                .join("\n"),
            other => panic!("expected a run list, got {other:?}"),
        }
    }

    fn env_of(spec: &TargetSpec) -> HashMap<String, String> {
        match spec.config.get("env") {
            Some(Value::Map(m)) => m
                .iter()
                .map(|(k, v)| match v {
                    Value::String(s) => (k.clone(), s.clone()),
                    other => panic!("env value is not a string: {other:?}"),
                })
                .collect(),
            other => panic!("expected an env map, got {other:?}"),
        }
    }

    fn strings(v: Option<&Value>) -> Vec<String> {
        match v {
            Some(Value::List(l)) => l
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    other => panic!("not a string: {other:?}"),
                })
                .collect(),
            other => panic!("expected a list, got {other:?}"),
        }
    }

    #[test]
    fn dlv_addr_is_the_pinned_version() {
        assert_eq!(DLV_ADDR, addr().format());
        let parsed = hmodel::htaddr::parse_addr(DLV_ADDR).expect("DLV_ADDR parses");
        assert_eq!(version_from_pkg(parsed.package.as_str()), Some(DLV_VERSION));
    }

    #[test]
    fn version_from_pkg_rejects_other_packages() {
        assert_eq!(version_from_pkg("@heph/go/dlv"), None);
        assert_eq!(version_from_pkg("@heph/go/dlv/"), None);
        assert_eq!(version_from_pkg("@heph/go/dlv/v1/extra"), None);
        assert_eq!(version_from_pkg("@heph/go/dlvx/v1"), None);
        assert_eq!(version_from_pkg("@heph/go/toolchain/1.27.4"), None);
    }

    #[test]
    fn pinned_module_requires_the_pinned_delve_at_go_1_25() {
        // `go 1.25.0`, delve's own minimum, not the workspace's version: an older
        // `go_version` builds it under `GOTOOLCHAIN=local`.
        assert!(GO_MOD.lines().any(|l| l == "go 1.25.0"), "{GO_MOD}");
        assert!(
            GO_MOD
                .lines()
                .any(|l| l == format!("require github.com/go-delve/delve {DLV_VERSION}")),
            "{GO_MOD}"
        );
        // The sum of delve itself, and of its go.mod, is pinned.
        let delve = format!("github.com/go-delve/delve {DLV_VERSION} h1:");
        let delve_mod = format!("github.com/go-delve/delve {DLV_VERSION}/go.mod h1:");
        assert!(GO_SUM.lines().any(|l| l.starts_with(&delve)));
        assert!(GO_SUM.lines().any(|l| l.starts_with(&delve_mod)));
        // A `${` would be read as a heph substitution in the run.
        for (name, text) in [
            ("go.mod", GO_MOD),
            ("go.sum", GO_SUM),
            ("tools.go", TOOLS_GO),
        ] {
            assert!(!text.contains("${"), "{name} holds a substitution");
        }
    }

    #[test]
    fn dlv_spec_builds_the_pinned_module_with_the_hermetic_toolchain() {
        let spec = build_spec(addr(), "1.27.4");
        assert_eq!(spec.driver, "bash");
        assert_eq!(spec.addr, addr());

        let run = run_text(&spec);
        assert!(
            run.contains(
                "\"$GO\" build -trimpath -mod=readonly -modcacherw -o dlv \
                 github.com/go-delve/delve/cmd/dlv"
            ),
            "{run}"
        );
        // The hermetic SDK's `go`, never a `go` or `dlv` from the host PATH.
        assert!(run.contains("GO=\"$GOROOT/bin/go\""), "{run}");
        assert!(!run.contains("go install"), "{run}");
        assert!(!run.contains("@latest"), "{run}");
        assert!(
            !run.contains("which dlv") && !run.contains("command -v"),
            "{run}"
        );
        // The pinned files are written verbatim, from the embedded pins.
        assert!(run.contains("'go 1.25.0'"), "{run}");
        assert!(
            run.contains(&format!(
                "'require github.com/go-delve/delve {DLV_VERSION}'"
            )),
            "{run}"
        );
        assert!(run.contains("> go.sum"), "{run}");
        assert!(run.contains("GOMODCACHE=\"$PWD/"), "{run}");

        // Staged SDK dep, hermetic: no host PATH passed through.
        let deps = match spec.config.get("deps") {
            Some(Value::Map(m)) => m.clone(),
            other => panic!("expected a deps map, got {other:?}"),
        };
        let sdk = strings(deps.get("gosdk"));
        assert_eq!(sdk.len(), 1);
        assert!(
            sdk[0].starts_with("//@heph/go/toolchain/1.27.4:go"),
            "{sdk:?}"
        );

        let pass = strings(spec.config.get("runtime_pass_env"));
        let expected: Vec<String> = FETCH_ACCESS_ENV.iter().map(|s| s.to_string()).collect();
        assert_eq!(pass, expected);
        assert!(!pass.iter().any(|n| n == "PATH" || n == "GOFLAGS"));

        assert_eq!(
            strings(match spec.config.get("out") {
                Some(Value::Map(m)) => m.get(DLV_NAME),
                other => panic!("expected an out map, got {other:?}"),
            }),
            vec!["dlv".to_string()]
        );
    }

    #[test]
    fn dlv_env_pins_the_host_platform_and_the_module_mode() {
        let env = env_of(&build_spec(addr(), "1.27.4"));
        let expected: HashMap<String, String> = [
            ("GOOS", current_goos()),
            ("GOARCH", current_goarch()),
            ("CGO_ENABLED", "0".to_string()),
            ("GOTOOLCHAIN", "local".to_string()),
            ("GOWORK", "off".to_string()),
            ("GOFLAGS", "-mod=readonly".to_string()),
            ("GOENV", "off".to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        assert_eq!(env, expected);
    }

    #[test]
    fn dlv_spec_under_the_host_toolchain_keeps_its_pass_env() {
        // The host toolchain needs `PATH` to find `go`; the fetch names join it.
        let spec = build_spec(addr(), "host");
        let pass = strings(spec.config.get("runtime_pass_env"));
        assert!(pass.iter().any(|n| n == "PATH"), "{pass:?}");
        for name in FETCH_ACCESS_ENV {
            assert_eq!(pass.iter().filter(|n| n == name).count(), 1, "{name}");
        }
    }

    #[test]
    fn dlv_spec_never_lets_the_host_goflags_through() {
        // The exec driver applies `runtime_pass_env` after `env`, so a host
        // `GOFLAGS` passed through would replace the hashed `-mod=readonly`
        // with flags (`-tags=…`, `-ldflags=…`) no hash sees.
        for toolchain in ["host", "//tools/go:go", "1.27.4"] {
            let spec = build_spec(addr(), toolchain);
            let pass = strings(spec.config.get("runtime_pass_env"));
            assert!(
                !pass.iter().any(|n| n == "GOFLAGS"),
                "{toolchain}: {pass:?}"
            );
            assert_eq!(
                env_of(&spec).get("GOFLAGS").map(String::as_str),
                Some("-mod=readonly"),
                "{toolchain}"
            );
        }
    }

    #[test]
    fn dlv_spec_passes_no_name_its_hashed_env_sets() {
        // Any name in both would have the host's value replace the hashed one
        // at run time, whichever toolchain put it on the pass-through list.
        for toolchain in ["host", "//tools/go:go", "1.27.4"] {
            let spec = build_spec(addr(), toolchain);
            let pass = strings(spec.config.get("runtime_pass_env"));
            let env = env_of(&spec);
            let both: Vec<&String> = pass.iter().filter(|n| env.contains_key(*n)).collect();
            assert!(
                both.is_empty(),
                "{toolchain}: {both:?} are hashed and passed"
            );
        }
    }

    #[test]
    fn write_file_cmd_quotes_every_line() {
        assert_eq!(
            write_file_cmd("f", "a b\nit's\n\n"),
            r"printf '%s\n' 'a b' 'it'\''s' '' > f"
        );
    }

    /// A nix shell's `DEVELOPER_DIR`: an Apple SDK with no `debugserver`.
    const NIX_SDK: &str = "/nix/store/0000-apple-sdk-14.4";

    /// Runs [`DEBUGSERVER_LAUNCHER`] over a command that prints what delve
    /// would see, `<DELVE_DEBUGSERVER_PATH>|<DEVELOPER_DIR>`, under a nix
    /// `DEVELOPER_DIR` and `debugserver_path` as the caller's
    /// `DELVE_DEBUGSERVER_PATH`.
    fn launch(debugserver_path: Option<&str>) -> std::process::Output {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", DEBUGSERVER_LAUNCHER, "sh", "/bin/sh", "-c"])
            .arg(r#"printf '%s|%s' "$DELVE_DEBUGSERVER_PATH" "$DEVELOPER_DIR""#)
            .env("DEVELOPER_DIR", NIX_SDK)
            .env_remove("DELVE_DEBUGSERVER_PATH");
        if let Some(path) = debugserver_path {
            cmd.env("DELVE_DEBUGSERVER_PATH", path);
        }
        cmd.output().expect("run /bin/sh")
    }

    const INSTALL_HINT: &str = "install the Xcode Command Line Tools (`xcode-select --install`)";

    /// A `DELVE_DEBUGSERVER_PATH` the caller set wins, as it does in delve,
    /// and `DEVELOPER_DIR` reaches delve unchanged.
    #[test]
    fn launcher_keeps_the_callers_debugserver() {
        let out = launch(Some("/opt/debugserver"));
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("/opt/debugserver|{NIX_SDK}")
        );
    }

    /// With no Xcode and no Command Line Tools (every Linux host), the run
    /// fails with D18's hint before delve starts, rather than letting delve
    /// fall back to an `lldb-server` that cannot attach.
    #[cfg(target_os = "linux")]
    #[test]
    fn launcher_without_a_debugserver_fails_with_the_install_hint() {
        let out = launch(None);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(out.stdout.is_empty(), "delve ran: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(INSTALL_HINT), "{stderr}");
    }

    /// Under a nix `DEVELOPER_DIR`, the launcher hands delve the host's
    /// `debugserver` from the selected Xcode or Command Line Tools, and
    /// leaves `DEVELOPER_DIR` as it was. A Mac with neither gets the hint.
    #[cfg(target_os = "macos")]
    #[test]
    fn launcher_finds_the_host_debugserver_past_a_nix_developer_dir() {
        let selected = std::process::Command::new("/usr/bin/xcode-select")
            .arg("-p")
            .env_remove("DEVELOPER_DIR")
            .output()
            .expect("run xcode-select");
        let clt = std::path::Path::new(
            "/Library/Developer/CommandLineTools/Library/PrivateFrameworks/\
             LLDB.framework/Versions/A/Resources/debugserver",
        );
        let out = launch(None);
        if !selected.status.success() && !clt.exists() {
            assert_eq!(out.status.code(), Some(1), "{out:?}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains(INSTALL_HINT), "{stderr}");
            return;
        }
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let (path, developer_dir) = stdout.split_once('|').expect("two fields");
        assert_eq!(developer_dir, NIX_SDK);
        assert!(path.ends_with("/debugserver"), "{path}");
        assert!(!path.starts_with(NIX_SDK), "{path}");
        assert!(std::path::Path::new(path).is_file(), "{path}");
    }
}
