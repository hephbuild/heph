use crate::plugingo::addr_util::{go_host_pass_env_config, go_run_prelude, to_run_value};
use crate::plugingo::cc_toolchain;
use crate::plugingo::factors::{DEBUG_GCFLAGS, Factors, VariantRef};
use crate::plugingo::listed;
use crate::plugingo::toolchain::{TOOLCHAIN_TOOL_GROUP, toolchain_tool_addr};
use hcore::htvalue::Value;
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use hplugin::provider::TargetSpec;
use std::collections::HashMap;

/// Package the std-library `install` target lives in.
pub const STD_PKG: &str = "@heph/go/std";

/// Derive a unique archive filename from an import path so that multiple archives
/// can coexist in the same sandbox directory without overwriting each other.
/// e.g. "fmt" → "fmt.a", "internal/chacha8rand" → "internal_chacha8rand.a"
pub fn archive_filename(import_path: &str) -> String {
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
    format!("{}.a", sanitized)
}

/// Address of the `@heph/go/std:install` target for the given variant.
pub fn install_addr(vref: &VariantRef) -> Addr {
    Addr::new(PkgBuf::from(STD_PKG), "install".to_string(), vref.to_args())
}

/// Sandbox-relative dir the std archives land in after `go install std`, e.g.
/// `goroot/pkg/linux_amd64`. The install target's package (`@heph/go/std`) is
/// prepended by the engine, so consumers read from
/// `$WORKSPACE_ROOT/@heph/go/std/goroot/pkg/<goos>_<goarch>`.
///
/// A race build installs alongside under `<goos>_<goarch>_race` — the
/// `-installsuffix race` layout `go install -race` writes and `go tool link`
/// expects. The two sets are genuinely different archives (every std package is
/// instrumented, and `//go:build race` files change the sources), so they must
/// not share a directory.
fn pkg_subdir(factors: &Factors) -> String {
    let suffix = if factors.race { "_race" } else { "" };
    format!("goroot/pkg/{}_{}{}", factors.goos, factors.goarch, suffix)
}

/// Build the `@heph/go/std:install` target: compile the *entire* standard
/// library from source using the hermetic SDK, mirroring the `v1` plugin's
/// `stdInstall`. A fresh Go SDK ships no precompiled `pkg/*.a`, so we copy
/// `$GOROOT` to a writable tree and `go install std` into it (with
/// `installgoroot=all`), then dump `go list -json std` for downstream metadata.
///
/// The toolchain is a tool (D3), in the group `go`, staged per file and
/// read-only like every other Go consumer's: `$GOROOT` is what its `go`
/// reports ([`go_run_prelude`]), in every `gotool` mode.
pub fn install_spec(
    addr: Addr,
    factors: &Factors,
    go_version: &str,
    cctool_addr: &str,
) -> anyhow::Result<TargetSpec> {
    let subdir = pkg_subdir(factors);

    let mut run = go_run_prelude();
    // A race build that needs cgo compiles C here (`runtime/cgo`, and the cgo
    // half of `runtime/race`), so point `go` at the staged compiler. No-op for
    // every other build — see `cc_toolchain`.
    run.extend(cc_toolchain::cc_prelude(&factors.goos, factors.race));
    run.extend([
        // Copy the staged GOROOT into a writable tree so `go install` can
        // populate pkg/. `-L` dereferences symlinks: staged dep files may be
        // symlinks into the read-only artifact cache, and a plain copy would
        // leave LGOROOT pointing back at it (so `chmod -R u+w` would try to
        // mutate the cache).
        //
        // No platform branch and no absolute path. This used to pick
        // `/bin/cp -RLX` on Darwin, because BSD `cp` copies xattrs and trips
        // EPERM on the FUSE overlay, and `-X` suppresses that.
        //
        // Both halves of that were wrong once an environment can be named. `-X`
        // is BSD-only and GNU `cp` rejects it outright, while `uname` says
        // Darwin for a Mac inside a devenv whose `PATH` leads with nixpkgs
        // coreutils; and `/bin/cp` reaches outside the sandbox for a host
        // binary a container image or a NixOS box need not have.
        //
        // So the flag goes. Its only exposure is macOS under `fuse.enabled`;
        // elsewhere the copied xattrs are inert metadata on a scratch GOROOT,
        // and Linux has none to copy. Deliberate call — see the matching note
        // in `thirdparty::build_download_spec`.
        "LGOROOT=\"$PWD/goroot\"".to_string(),
        "rm -rf \"$LGOROOT\"".to_string(),
        "cp -RL \"$GOROOT\" \"$LGOROOT\"".to_string(),
        "export GOROOT=\"$LGOROOT\"".to_string(),
        "chmod -R u+w \"$GOROOT\"".to_string(),
        // A throwaway module keeps `go` from reading the workspace go.mod.
        "echo 'module heph_std' > go.mod".to_string(),
        format!(
            "\"$GOROOT/bin/go\" install --trimpath{}{} std",
            if factors.race { " -race" } else { "" },
            // The debug tree compiles std as `dlv test` does. The variant's
            // own gcflags never reach std, so only `-N -l` is added.
            if factors.debug {
                format!(" '-gcflags=all={}'", DEBUG_GCFLAGS.join(" "))
            } else {
                String::new()
            }
        ),
        format!(
            "\"$GOROOT/bin/go\" list{} -json std > \"{subdir}/list.json\"",
            if factors.race { " -race" } else { "" }
        ),
    ]);

    let mut tools: HashMap<String, Value> = HashMap::from([(
        TOOLCHAIN_TOOL_GROUP.to_string(),
        Value::List(vec![Value::String(
            toolchain_tool_addr(go_version)?.format(),
        )]),
    )]);
    if let Some((cc_group, cc_val)) =
        cc_toolchain::cc_tool(cctool_addr, &factors.goos, factors.race)
    {
        tools.insert(cc_group, cc_val);
    }

    let mut config: HashMap<String, Value> = HashMap::new();
    config.insert("run".to_string(), to_run_value(run));
    config.insert("tools".to_string(), Value::Map(tools));
    if let Some((pe_k, pe_v)) = go_host_pass_env_config(go_version) {
        config.insert(pe_k, pe_v);
    }
    // A staged C compiler still needs `PATH` to reach its own subprograms (`as`,
    // `ld`); without it cgo fails with `cannot execute 'as'`. Merged rather than
    // set so a non-hermetic toolchain's passthrough above survives. No-op unless
    // this build needs a compiler.
    cc_toolchain::merge_runtime_pass_env(&mut config, &factors.goos, factors.race);
    config.insert(
        "out".to_string(),
        Value::Map(HashMap::from([
            (
                "pkg".to_string(),
                Value::List(vec![Value::String(format!("{subdir}/"))]),
            ),
            (
                "list".to_string(),
                Value::List(vec![Value::String(format!("{subdir}/list.json"))]),
            ),
        ])),
    );
    // Hashed env pins the target platform + cgo so std archives don't bleed
    // across factor variants. GODEBUG forces `go install std` to write pkg/.
    // GOENV=off: a `go env -w` file under the host's `HOME` (a `GOFLAGS`,
    // say) would change the archives under the same key (D20).
    config.insert(
        "env".to_string(),
        Value::Map(HashMap::from([
            ("GOOS".to_string(), Value::String(factors.goos.clone())),
            ("GOARCH".to_string(), Value::String(factors.goarch.clone())),
            (
                "CGO_ENABLED".to_string(),
                Value::String(factors.cgo_enabled_value().to_string()),
            ),
            (
                "GOTOOLCHAIN".to_string(),
                Value::String("local".to_string()),
            ),
            ("GOWORK".to_string(), Value::String("off".to_string())),
            ("GOENV".to_string(), Value::String("off".to_string())),
            (
                "GODEBUG".to_string(),
                Value::String("installgoroot=all".to_string()),
            ),
        ])),
    );

    Ok(TargetSpec {
        addr,
        driver: "bash".to_string(),
        config,
        labels: vec!["go-build".to_string(), "go-std-install".to_string()],
        ..Default::default()
    })
}

/// Dep group (and `read_only_deps` entry) of a std `build_lib`'s `install` dep.
pub const STD_INSTALL_DEP_GROUP: &str = "install";

/// Build the `@heph/go/std/<import>:build_lib` target: extract a single
/// precompiled archive from the `install` output. Mirrors `v1`'s `stdLibBuild` —
/// a single file copy, no Go invocation, so it carries no SDK dep.
///
/// The `install` dep is the whole `pkg/<os>_<arch>/` tree (~200 MB) and each
/// `build_lib` reads one archive of it, so it is staged read-only: materialized
/// once in the shared stage and linked into every sandbox, instead of unpacked
/// in full per sandbox. The archive is therefore `cp`'d, not `mv`'d — a move
/// would act on the stage (or a link into it), and the output must be a
/// regular file the target owns.
pub fn build_spec(
    addr: Addr,
    import_path: &str,
    factors: &Factors,
    vref: &VariantRef,
) -> TargetSpec {
    let out_file = archive_filename(import_path);
    let subdir = pkg_subdir(factors);

    let run = vec![
        // The install target's `pkg` output is staged at this stable path.
        format!("cp \"$WORKSPACE_ROOT/{STD_PKG}/{subdir}/{import_path}.a\" \"{out_file}\""),
    ];

    let mut deps: HashMap<String, Value> = HashMap::new();
    deps.insert(
        STD_INSTALL_DEP_GROUP.to_string(),
        Value::List(vec![Value::String(format!(
            "{}|pkg",
            install_addr(vref).format()
        ))]),
    );

    let mut config: HashMap<String, Value> = HashMap::new();
    config.insert("run".to_string(), to_run_value(run));
    config.insert("deps".to_string(), Value::Map(deps));
    config.insert(
        "read_only_deps".to_string(),
        Value::List(vec![Value::String(STD_INSTALL_DEP_GROUP.to_string())]),
    );
    config.insert(
        "out".to_string(),
        // The link archive only: a `go install std` archive is not split, so
        // a compile reads std from here too (I4).
        Value::Map(HashMap::from([(
            crate::plugingo::addr_util::LIB_ARCHIVE_GROUP.to_string(),
            Value::List(vec![Value::String(out_file)]),
        )])),
    );

    TargetSpec {
        addr,
        driver: listed::DRIVER_BASH.to_string(),
        config,
        labels: listed::owned(listed::BUILD),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmodel::htpkg::PkgBuf;

    /// Go version under test.
    const V: &str = crate::plugingo::toolchain::DEFAULT_GO_VERSION;

    fn run_str(spec: &TargetSpec) -> String {
        match spec.config.get("run").unwrap() {
            Value::String(s) => s.clone(),
            Value::List(v) => v
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.as_str(),
                    _ => panic!("run entry not a string"),
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => panic!("run not string or list"),
        }
    }

    fn build_lib_addr() -> Addr {
        Addr::new(
            PkgBuf::from("@heph/go/std/fmt"),
            "build_lib".to_string(),
            Default::default(),
        )
    }

    fn test_factors() -> Factors {
        Factors {
            goos: "linux".into(),
            goarch: "amd64".into(),
            build_tags: vec![],
            ..Default::default()
        }
    }

    fn test_vref() -> VariantRef {
        VariantRef::new("dev", "")
    }

    fn install(factors: &Factors, go_version: &str) -> TargetSpec {
        install_spec(install_addr(&test_vref()), factors, go_version, CC).expect("install spec")
    }

    fn string_map(spec: &TargetSpec, key: &str) -> HashMap<String, Value> {
        match spec.config.get(key) {
            Some(Value::Map(m)) => m.clone(),
            other => panic!("expected a {key} map: {other:?}"),
        }
    }

    fn tool_addrs(spec: &TargetSpec, group: &str) -> Vec<String> {
        match string_map(spec, "tools").get(group) {
            Some(Value::List(v)) => v
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    other => panic!("tool entry not a string: {other:?}"),
                })
                .collect(),
            other => panic!("expected tool group {group:?}: {other:?}"),
        }
    }

    /// Every `gotool` mode names its toolchain target in the `go` tool group,
    /// never as a dep (D3, D8), and the prelude takes the `go` entry by name
    /// and asks it for GOROOT in the probe environment (D15, D30): no
    /// `$SRC_GOSDK` guess, no staged-path arithmetic.
    #[test]
    fn std_install_takes_the_toolchain_as_a_tool() {
        use crate::plugingo::toolchain;
        for (gotool, want) in [
            (V, toolchain::toolchain_addr(V).format()),
            (toolchain::HOST, toolchain::host_toolchain_addr().format()),
            ("//tools:go", "//tools:go".to_string()),
        ] {
            let spec = install(&test_factors(), gotool);
            assert_eq!(
                tool_addrs(&spec, TOOLCHAIN_TOOL_GROUP),
                vec![want],
                "{gotool}"
            );
            assert!(
                !spec.config.contains_key("deps"),
                "{gotool}: the toolchain is a tool, not a dep: {:?}",
                spec.config.get("deps")
            );
            assert!(!spec.config.contains_key("read_only_deps"), "{gotool}");
            let run = run_str(&spec);
            assert!(
                run.contains(
                    r#"GOROOT="$(unset GOROOT; GOENV=off GOTOOLCHAIN=local GOWORK=off go env GOROOT)""#
                ),
                "{gotool}: GOROOT is what the go on PATH reports in the probe env: {run}"
            );
            assert!(!run.contains("for t in $TOOL_GO"), "{gotool}: {run}");
            assert!(!run.contains("SRC_GOSDK"), "{gotool}: {run}");
            assert!(!run.contains("[ -d"), "{gotool}: {run}");
            assert!(
                !run.contains("$WORKSPACE_ROOT/@heph/go/toolchain"),
                "{gotool}: {run}"
            );
        }
    }

    /// The prelude, run by `bash` with a `PATH` holding the toolchain's `go` and
    /// `gofmt` (O4), runs that `go` and exports what it reports for GOROOT,
    /// with `GOROOT` unset and the probe variables set even when the caller
    /// exported other values (D30).
    #[test]
    fn std_install_prelude_probes_the_go_on_path_in_the_fixed_env() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake = |bin: &std::path::Path, name: &str, body: &str| {
            std::fs::create_dir_all(bin).expect("bin");
            let p = bin.join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).expect("write");
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            p.to_str().expect("utf-8").to_string()
        };
        let bin = dir.path().join("bin");
        let gofmt = fake(&bin, "gofmt", "echo gofmt-was-run; exit 3");
        let go = fake(
            &bin,
            "go",
            r#"echo "/probed|GOROOT=${GOROOT-unset}|$GOENV|$GOTOOLCHAIN|$GOWORK|$*""#,
        );
        let mut script = go_run_prelude().join("\n");
        script.push_str("\nprintf '%s' \"$GOROOT\"");
        let bash = crate::plugingo::addr_util::host_bash();
        let out = std::process::Command::new(&bash)
            .args(["-u", "-e", "-c", &script])
            .env("PATH", &bin)
            .env("TOOL_GO", format!("{gofmt} {go}"))
            .env("GOROOT", "/from/a/runner")
            .env("GOENV", "/home/x/.config/go/env")
            .env("GOTOOLCHAIN", "auto")
            .current_dir(dir.path())
            .output()
            .expect("bash");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "/probed|GOROOT=unset|off|local|off|env GOROOT"
        );

        // No `go` on PATH, only `gofmt`: a named error, not a run of `gofmt`.
        let only_gofmt = dir.path().join("only-gofmt");
        let gofmt = fake(&only_gofmt, "gofmt", "echo gofmt-was-run; exit 3");
        let out = std::process::Command::new(&bash)
            .args(["-u", "-e", "-c", &script])
            .env("PATH", &only_gofmt)
            .env("TOOL_GO", &gofmt)
            .current_dir(dir.path())
            .output()
            .expect("bash");
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("no staged go is on PATH"), "{stderr}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("gofmt-was-run"));
    }

    /// A launcher whose file is named `go1.27` stages no `go`, so `PATH` falls
    /// through to a host `go` later on it (host and target modes pass the host
    /// `PATH` through). The prelude refuses that `go` instead of probing it,
    /// names what it found, and says what the toolchain target must output.
    #[test]
    fn std_install_prelude_refuses_a_host_go_behind_the_staged_tool() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake = |bin: &std::path::Path, name: &str| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(bin).expect("bin");
            let p = bin.join(name);
            std::fs::write(&p, "#!/bin/sh\necho host-go-was-run\n").expect("write");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            p.to_str().expect("utf-8").to_string()
        };
        let staged = dir.path().join("sandbox/bin");
        let launcher = fake(&staged, "go1.27");
        let host = dir.path().join("host/bin");
        let host_go = fake(&host, "go");
        let mut script = go_run_prelude().join("\n");
        script.push_str("\nprintf '%s' \"$GOROOT\"");
        let out = std::process::Command::new(crate::plugingo::addr_util::host_bash())
            .args(["-u", "-e", "-c", &script])
            .env(
                "PATH",
                std::env::join_paths([&staged, &host]).expect("PATH"),
            )
            .env("TOOL_GO", &launcher)
            .current_dir(dir.path())
            .output()
            .expect("bash");
        assert!(!out.status.success(), "{out:?}");
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("host-go-was-run"),
            "{out:?}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("no staged go is on PATH"), "{stderr}");
        assert!(stderr.contains(&host_go), "names what it found: {stderr}");
        assert!(
            stderr.contains("the Go toolchain target must output exactly one file named 'go'"),
            "{stderr}"
        );
        assert!(
            stderr.contains("'The contract' in docs/GO_MODULES.md"),
            "{stderr}"
        );
    }

    /// `GOENV=off` is in std:install's hashed env, so a `go env -w` file under
    /// the host's `HOME` cannot change its archives (D20); and the probe the
    /// prelude runs pins it too.
    #[test]
    fn std_install_runs_with_goenv_off() {
        use crate::plugingo::toolchain;
        for gotool in [V, toolchain::HOST, "//tools:go"] {
            let spec = install(&test_factors(), gotool);
            let env = string_map(&spec, "env");
            assert_eq!(
                env.get("GOENV"),
                Some(&Value::String("off".to_string())),
                "{gotool}"
            );
            assert!(!env.contains_key("GOFLAGS"), "{gotool}: {env:?}");
            if let Some(Value::List(pass)) = spec.config.get("runtime_pass_env") {
                assert!(
                    !pass.contains(&Value::String("GOFLAGS".to_string())),
                    "{gotool}: {pass:?}"
                );
            }
            assert!(
                run_str(&spec).contains(&toolchain::go_probe_env_shell()),
                "{gotool}"
            );
        }
    }

    /// A linux race build stages the `cctool` as a tool in the `cc` group
    /// (D12), and takes the `cc` its files put on `PATH`.
    #[test]
    fn race_install_takes_cctool_as_a_tool() {
        let spec = install(&race_factors("linux"), V);
        assert_eq!(
            tool_addrs(&spec, cc_toolchain::CC_TOOL_GROUP),
            vec![CC.to_string()]
        );
        assert!(!spec.config.contains_key("deps"));
        let run = run_str(&spec);
        assert!(run.contains("command -v cc"), "{run}");
        assert!(run.contains(r#"CC="$heph_found""#), "{run}");
        assert!(!run.contains("SRC_CC"), "{run}");
    }

    /// The GOROOT copy must run under whatever `cp` the environment provides.
    ///
    /// It used to be `/bin/cp -RLX` on Darwin. `-X` (suppress xattr copy) is a
    /// BSD flag that GNU `cp` rejects outright, and `uname` cannot tell the two
    /// apart any more: a Mac inside a devenv reports Darwin while its `PATH`
    /// leads with nixpkgs coreutils. `/bin/cp` answered the dialect by reaching
    /// outside the sandbox for a host binary a container or a NixOS box need not
    /// have.
    ///
    /// So neither may come back. Dropping `-X` is a deliberate trade: its only
    /// exposure is macOS under `fuse.enabled`, where the EPERM it avoided may
    /// return.
    #[test]
    fn test_install_copies_goroot_with_a_portable_cp() {
        let spec = install(&test_factors(), V);
        let run = run_str(&spec);
        assert!(
            run.contains("cp -RL \"$GOROOT\" \"$LGOROOT\""),
            "the GOROOT copy must be a plain, PATH-resolved `cp -RL`: {run}"
        );
        assert!(!run.contains("/bin/cp"), "must not name a host path: {run}");
        assert!(
            !run.contains("uname"),
            "the OS does not determine the `cp` dialect once a runner supplies \
             the environment: {run}"
        );
    }

    #[test]
    fn test_install_builds_std_from_source() {
        let spec = install(&test_factors(), V);
        let run = run_str(&spec);
        assert!(
            run.contains("install --trimpath std"),
            "install must compile std from source: {run}"
        );
        assert!(run.contains("list -json std"), "install must dump std list");
        assert_eq!(spec.driver, "bash");
    }

    /// The pinned SDK reads nothing from the host: no passthrough at all.
    #[test]
    fn test_pinned_install_passes_no_host_env() {
        let spec = install(&test_factors(), V);
        assert!(
            !spec.config.contains_key("runtime_pass_env"),
            "{:?}",
            spec.config.get("runtime_pass_env")
        );
    }

    #[test]
    fn test_install_out_has_pkg_dir_and_list() {
        let spec = install(&test_factors(), V);
        let out = match spec.config.get("out").unwrap() {
            Value::Map(m) => m,
            _ => panic!("out must be map"),
        };
        assert!(matches!(
            out.get("pkg").unwrap(),
            Value::List(v) if matches!(&v[0], Value::String(s) if s == "goroot/pkg/linux_amd64/")
        ));
        assert!(out.contains_key("list"));
    }

    #[test]
    fn test_install_env_sets_installgoroot_and_target_platform() {
        let factors = Factors {
            goos: "darwin".into(),
            goarch: "arm64".into(),
            build_tags: vec![],
            ..Default::default()
        };
        let spec = install(&factors, V);
        let env = match spec.config.get("env").unwrap() {
            Value::Map(m) => m,
            _ => panic!("env must be map"),
        };
        assert!(matches!(env.get("GODEBUG"), Some(Value::String(s)) if s == "installgoroot=all"));
        assert!(matches!(env.get("GOOS"), Some(Value::String(s)) if s == "darwin"));
        assert!(matches!(env.get("GOARCH"), Some(Value::String(s)) if s == "arm64"));
    }

    #[test]
    fn test_build_lib_extracts_from_install() {
        let spec = build_spec(build_lib_addr(), "fmt", &test_factors(), &test_vref());
        let run = run_str(&spec);
        assert!(
            run.contains("@heph/go/std/goroot/pkg/linux_amd64/fmt.a"),
            "build_lib must copy the archive from the install output: {run}"
        );
        assert_eq!(spec.driver, "bash");
    }

    /// The `install` dep is the whole ~200 MB `pkg/<os>_<arch>/` tree. Unpacked
    /// per sandbox, a dozen concurrent `build_lib`s held ~5.5 GB; staged
    /// read-only it is materialized once and linked in. A read-only stage
    /// cannot be moved out of, so the archive must be copied.
    #[test]
    fn test_build_lib_stages_install_read_only_and_copies_out_of_it() {
        let spec = build_spec(build_lib_addr(), "fmt", &test_factors(), &test_vref());
        let read_only = match spec.config.get("read_only_deps") {
            Some(Value::List(v)) => v,
            other => panic!("build_lib must set read_only_deps: {other:?}"),
        };
        assert!(
            read_only
                .iter()
                .any(|v| matches!(v, Value::String(s) if s == STD_INSTALL_DEP_GROUP)),
            "the install dep must be read-only: {read_only:?}"
        );
        let run = run_str(&spec);
        assert!(
            run.lines().all(|l| !l.trim_start().starts_with("mv ")),
            "build_lib must not mv out of the read-only install stage: {run}"
        );
        assert!(
            run.trim_start().starts_with("cp "),
            "build_lib copies the archive into its own output: {run}"
        );
    }

    #[test]
    fn test_build_lib_deps_on_install() {
        let spec = build_spec(build_lib_addr(), "fmt", &test_factors(), &test_vref());
        let deps = match spec.config.get("deps").unwrap() {
            Value::Map(m) => m,
            _ => panic!("deps must be map"),
        };
        let install = match deps.get("install").unwrap() {
            Value::List(v) => v,
            _ => panic!("install dep must be list"),
        };
        assert!(
            matches!(&install[0], Value::String(s) if s.contains("@heph/go/std:install") && s.ends_with("|pkg")),
            "build_lib must dep on the install pkg output: {install:?}"
        );
    }

    #[test]
    fn test_build_lib_carries_no_toolchain() {
        // build_lib is a pure copy; pulling the whole SDK in would be wasteful.
        let spec = build_spec(build_lib_addr(), "fmt", &test_factors(), &test_vref());
        assert!(!spec.config.contains_key("tools"));
        assert_eq!(string_map(&spec, "deps").len(), 1, "only the install dep");
    }

    #[test]
    fn test_build_lib_out_group() {
        let spec = build_spec(build_lib_addr(), "fmt", &test_factors(), &test_vref());
        let out = spec.config.get("out").unwrap();
        assert!(matches!(out, Value::Map(m) if m.contains_key("a")));
    }

    #[test]
    fn test_archive_filename_sanitizes() {
        assert_eq!(archive_filename("fmt"), "fmt.a");
        assert_eq!(
            archive_filename("internal/chacha8rand"),
            "internal_chacha8rand.a"
        );
    }

    // ---- race ----

    fn race_factors(goos: &str) -> Factors {
        Factors {
            goos: goos.into(),
            goarch: "arm64".into(),
            race: true,
            ..Default::default()
        }
    }

    const CC: &str = "//@heph/bin:cc";

    /// A race build installs std with `-race`, into the `_race` directory
    /// `go install -race` writes and the linker expects. The two archive sets are
    /// genuinely different, so they must not share a directory.
    #[test]
    fn race_install_uses_race_flag_and_its_own_pkg_dir() {
        let spec = install(&race_factors("linux"), V);
        let run = run_str(&spec);
        assert!(
            run.contains("install --trimpath -race std"),
            "std must be compiled with -race: {run}"
        );
        assert!(
            run.contains("goroot/pkg/linux_arm64_race"),
            "race archives belong in their own pkg dir: {run}"
        );
        // `go list` has to agree with the install, or it reports the non-race
        // file set and import graph for archives that were built racy.
        assert!(run.contains("list -race -json std"), "{run}");
    }

    #[test]
    fn non_race_install_is_unchanged() {
        let spec = install(&test_factors(), V);
        let run = run_str(&spec);
        assert!(run.contains("install --trimpath std"), "{run}");
        assert!(
            !run.contains("-race"),
            "no race flag on an ordinary build: {run}"
        );
        assert!(!run.contains("_race"), "{run}");
    }

    /// `build_lib` extracts from whichever pkg dir its factors name, so a race
    /// consumer reads the race archive rather than silently getting the ordinary
    /// one.
    #[test]
    fn race_build_lib_reads_the_race_archive() {
        let vref = test_vref().with_race(true);
        let spec = build_spec(
            build_lib_addr(),
            "runtime/race",
            &race_factors("linux"),
            &vref,
        );
        let run = run_str(&spec);
        assert!(
            run.contains("goroot/pkg/linux_arm64_race/runtime/race.a"),
            "{run}"
        );
        // …and it deps on the race flavour of the install, not the ordinary one.
        let deps = match spec.config.get("deps").unwrap() {
            Value::Map(m) => m.clone(),
            other => panic!("expected deps map: {other:?}"),
        };
        let install = match deps.get("install").unwrap() {
            Value::List(v) => match &v[0] {
                Value::String(s) => s.clone(),
                other => panic!("expected string: {other:?}"),
            },
            other => panic!("expected list: {other:?}"),
        };
        assert!(install.contains("race=1"), "{install}");
    }

    /// linux race needs cgo, so the compiler is staged and `CC` points at it.
    #[test]
    fn linux_race_install_stages_a_c_compiler() {
        let spec = install(&race_factors("linux"), V);
        assert!(
            string_map(&spec, "tools").contains_key(cc_toolchain::CC_TOOL_GROUP),
            "linux race must stage a C compiler"
        );
        assert!(run_str(&spec).contains("export CC"), "{}", run_str(&spec));
        let env = match spec.config.get("env").unwrap() {
            Value::Map(m) => m.clone(),
            other => panic!("expected env map: {other:?}"),
        };
        assert!(matches!(env.get("CGO_ENABLED"), Some(Value::String(s)) if s == "1"));
        // The compiler finds `as`/`ld` through PATH; without it cgo dies with
        // `cannot execute 'as'`.
        let pass = match spec.config.get("runtime_pass_env") {
            Some(Value::List(v)) => v.clone(),
            other => panic!("expected runtime_pass_env list: {other:?}"),
        };
        assert!(pass.contains(&Value::String("PATH".to_string())));
    }

    /// darwin race stays hermetic: `runtime/race` is pure Go plus a syso there,
    /// so no compiler dep, no cgo, no PATH passthrough.
    #[test]
    fn darwin_race_install_needs_no_c_compiler() {
        let spec = install(&race_factors("darwin"), V);
        assert!(!string_map(&spec, "tools").contains_key(cc_toolchain::CC_TOOL_GROUP));
        assert!(!run_str(&spec).contains("export CC"));
        let env = match spec.config.get("env").unwrap() {
            Value::Map(m) => m.clone(),
            other => panic!("expected env map: {other:?}"),
        };
        assert!(matches!(env.get("CGO_ENABLED"), Some(Value::String(s)) if s == "0"));
        assert!(!spec.config.contains_key("runtime_pass_env"));
    }
}
