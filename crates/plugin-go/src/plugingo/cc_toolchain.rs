//! The C compiler a **race** build needs, and only where it needs one.
//!
//! Go's race detector ships as a prebuilt TSan runtime that has to be reachable
//! from Go code. On darwin that link is pure Go — `runtime/race/race_darwin_*.go`
//! carries the syso-derived symbol information — so a darwin race build stays as
//! hermetic as an ordinary one and never comes near this module. Everywhere else
//! `runtime/race` is a **cgo** package, so building the standard library with
//! `-race` means compiling C, which means a C compiler.
//!
//! Only [`crate::plugingo::target_std::install_spec`] uses it: `go install -race
//! std` is the single step that compiles C. The per-package compiles are pure Go
//! either way, and the link resolves the TSan runtime internally — both were
//! verified to succeed with an empty `PATH` and no compiler in sight.
//!
//! See [`crate::plugingo::factors::cgo_required`] for the platform rule.

use hcore::htvalue::Value;
use std::collections::HashMap;

/// Tool group the C compiler is staged under (D12): `$TOOL_CC`.
pub const CC_TOOL_GROUP: &str = "cc";

/// Default for the `cctool` provider option: the host's C compiler, exposed as a
/// target by the hostbin provider. Mirrors how `gotool = "//@heph/bin:go"`
/// reaches the host toolchain — an explicit, addressable dependency rather than
/// an ambient one, so pointing `cctool` at a hermetic compiler instead is a
/// one-line config change.
pub fn default_addr() -> String {
    "//@heph/bin:cc".to_string()
}

/// `(group, value)` tool entry staging the `cctool` target for a race build
/// that needs cgo, as a read-only tool staged per file like the Go toolchain
/// (D12). `None` when this build does not — an ordinary build, or a race build
/// on darwin — so no `cctool` target is ever resolved for them.
pub fn cc_tool(cctool_addr: &str, goos: &str, race: bool) -> Option<(String, Value)> {
    if !crate::plugingo::factors::cgo_required(goos, race) {
        return None;
    }
    Some((
        CC_TOOL_GROUP.to_string(),
        Value::List(vec![Value::String(cctool_addr.to_string())]),
    ))
}

/// Shell lines pointing `go` at the staged compiler, for a script that already
/// carries the [`cc_tool`] group. Empty when this build needs no compiler.
///
/// `$CC` is the `cc` on `PATH`, like the toolchain's `go`: the exec driver puts
/// every file the `cctool` target stages on the target's `PATH` by name, ahead
/// of anything else, so no pick is needed when it stages more than the
/// compiler. `command -v` resolves it to an absolute path, which `go` needs
/// since it re-invokes `CC` from various working directories.
pub fn cc_prelude(goos: &str, race: bool) -> Vec<String> {
    if !crate::plugingo::factors::cgo_required(goos, race) {
        return Vec::new();
    }
    vec![
        "CC=\"$(command -v cc)\" || { echo \"the cctool target put no cc on PATH: \\$TOOL_CC is '$TOOL_CC'\" >&2; exit 1; }"
            .to_string(),
        "export CC".to_string(),
    ]
}

/// Env names a cgo-enabled race build must see at run time, unhashed.
///
/// `PATH` is unavoidable: the C compiler finds its own subprograms (`as`, `ld`,
/// `cc1`) through it, and with an empty `PATH` cgo fails with
/// `cannot execute 'as'`. Runtime rather than hashed, matching how the plugin
/// already treats a non-hermetic toolchain's `PATH`. Empty when no compiler is
/// needed, so a hermetic build stays PATH-independent.
pub fn cc_runtime_pass_env(goos: &str, race: bool) -> Vec<String> {
    if crate::plugingo::factors::cgo_required(goos, race) {
        vec!["PATH".to_string()]
    } else {
        Vec::new()
    }
}

/// Merge [`cc_runtime_pass_env`] into an existing `runtime_pass_env` config value,
/// preserving whatever the caller already set and de-duplicating.
pub fn merge_runtime_pass_env(config: &mut HashMap<String, Value>, goos: &str, race: bool) {
    let extra = cc_runtime_pass_env(goos, race);
    if extra.is_empty() {
        return;
    }
    let mut names: Vec<String> = match config.get("runtime_pass_env") {
        Some(Value::List(v)) => v
            .iter()
            .filter_map(|x| match x {
                Value::String(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    for name in extra {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    config.insert(
        "runtime_pass_env".to_string(),
        Value::List(names.into_iter().map(Value::String).collect()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_cc_for_an_ordinary_build() {
        assert!(cc_tool("//@heph/bin:cc", "linux", false).is_none());
        assert!(cc_prelude("linux", false).is_empty());
        assert!(cc_runtime_pass_env("linux", false).is_empty());
    }

    #[test]
    fn no_cc_for_a_darwin_race_build() {
        // darwin's runtime/race is pure Go + a syso, so a race build there must
        // stay hermetic — no compiler dep, no PATH passthrough.
        assert!(cc_tool("//@heph/bin:cc", "darwin", true).is_none());
        assert!(cc_prelude("darwin", true).is_empty());
        assert!(cc_runtime_pass_env("darwin", true).is_empty());
    }

    #[test]
    fn linux_race_build_stages_the_compiler() {
        let (group, value) = cc_tool("//@heph/bin:cc", "linux", true).expect("cc tool");
        assert_eq!(group, CC_TOOL_GROUP);
        assert!(matches!(value, Value::List(v) if v.len() == 1));
        let prelude = cc_prelude("linux", true).join("\n");
        assert!(prelude.contains(r#"CC="$(command -v cc)""#), "{prelude}");
        assert!(!prelude.contains("$SRC_CC"), "{prelude}");
        assert_eq!(cc_runtime_pass_env("linux", true), vec!["PATH".to_string()]);
    }

    /// Run by `bash`, the prelude exports the absolute path of the `cc` on
    /// `PATH`, and names the missing compiler when there is none.
    #[test]
    fn cc_prelude_exports_the_cc_on_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        let cc = bin.join("cc");
        std::fs::write(&cc, "#!/bin/sh\nexit 0\n").expect("write");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cc, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let mut script = cc_prelude("linux", true).join("\n");
        script.push_str("\nprintf '%s' \"$CC\"");
        let bash = crate::plugingo::addr_util::host_bash();
        let run = |path: &std::path::Path| {
            std::process::Command::new(&bash)
                .args(["-u", "-e", "-c", &script])
                .env("PATH", path)
                .env("TOOL_CC", "x")
                .output()
                .expect("bash")
        };

        let out = run(&bin);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            cc.to_str().expect("utf-8")
        );

        let out = run(dir.path());
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("put no cc on PATH"), "{stderr}");
    }

    #[test]
    fn merge_runtime_pass_env_keeps_existing_names() {
        let mut config = HashMap::from([(
            "runtime_pass_env".to_string(),
            Value::List(vec![Value::String("HOME".to_string())]),
        )]);
        merge_runtime_pass_env(&mut config, "linux", true);
        let names = match config.get("runtime_pass_env") {
            Some(Value::List(v)) => v.clone(),
            other => panic!("expected list, got {other:?}"),
        };
        assert_eq!(
            names,
            vec![
                Value::String("HOME".to_string()),
                Value::String("PATH".to_string())
            ]
        );
    }

    #[test]
    fn merge_runtime_pass_env_does_not_duplicate() {
        let mut config = HashMap::from([(
            "runtime_pass_env".to_string(),
            Value::List(vec![Value::String("PATH".to_string())]),
        )]);
        merge_runtime_pass_env(&mut config, "linux", true);
        let names = match config.get("runtime_pass_env") {
            Some(Value::List(v)) => v.clone(),
            other => panic!("expected list, got {other:?}"),
        };
        assert_eq!(names, vec![Value::String("PATH".to_string())]);
    }

    #[test]
    fn merge_runtime_pass_env_is_a_noop_without_cgo() {
        let mut config: HashMap<String, Value> = HashMap::new();
        merge_runtime_pass_env(&mut config, "darwin", true);
        assert!(!config.contains_key("runtime_pass_env"));
    }
}
