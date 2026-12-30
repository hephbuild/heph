//! The cdylib plugin loader, against the cdylibs CI actually publishes.
//!
//! In-process tests construct `plugin-go` / `plugin-gh` directly and call
//! them through Rust generics — the dynamic seam is never crossed. Everything
//! that can only break at the seam is invisible to them: a symbol missing from
//! the built `.so`/`.dylib`, an ABI version the host refuses, a plugin whose
//! own statically-linked tokio/tracing misbehaves once loaded into a foreign
//! process, and the manifest → checksum → `dlopen` resolution chain.

mod common;

use std::process::{Output, Stdio};

use common::{
    BASE_CONFIG, Dist, RUN_DEADLINE, Workspace, describe, sha256_file, wait_output, write_manifest,
};

/// A shipped cdylib must load *and answer*. Merely dlopening proves little —
/// `inspect functions` renders the signatures the loaded plugin's function
/// metadata carried across the ABI, so a passing assertion means a real
/// round trip across the ABI seam with real data coming back.
#[test]
fn shipped_go_cdylib_loads_and_answers_across_the_abi() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("heph-go-plugin.json");
    let sum = sha256_file(&dylib).expect("hash go cdylib");
    write_manifest(&manifest, "go", &dylib, Some(&sum)).expect("write manifest");

    // `gotool: host` keeps the fixture offline: toolchain resolution is lazy, so
    // nothing is downloaded and no `go` is executed unless a Go target is built
    // — and none is. This test is about the loader, not about Go.
    ws.config(&format!(
        "{BASE_CONFIG}  - path: {}\n    options:\n      gotool: \"host\"\n",
        manifest.display()
    ))
    .expect("write config");

    let out = ws.run(&dist, &["inspect", "functions"]).expect("run");
    assert!(out.status.success(), "{}", describe(&out));

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("build_addr"),
        "go provider's `build_addr` did not come back across the seam: {}",
        describe(&out)
    );
}

/// **A driver inside a cdylib runs its target in the environment a runner
/// describes.**
///
/// This is the seam nothing else covers, and it shipped broken because of that.
/// A cdylib links its own copy of `execrunner`, whose host registry the engine
/// populated only in the *binary* — so a plugin driver under a runner failed
/// with "no runner host is installed in this component" no matter how correct
/// the engine side was. Every in-process test passed: `plugingo-e2e` links
/// `plugin-go` directly, and `exec_runner.rs` drives the builtin bash/exec
/// drivers. Neither crosses a real `dlopen`.
///
/// The proof does not need Go to succeed, or even to exist. `gotool = "host"`
/// resolves the toolchain by spawning a bare `go` **through the runner**, so a
/// `wrap` prefix that announces itself on stderr is evidence that a driver
/// living in the cdylib reached the host's registry across the ABI. Whatever
/// the Go build then does is beside the point.
#[test]
fn a_cdylib_driver_runs_its_target_through_the_hosts_runner() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("heph-go-plugin.json");
    let sum = sha256_file(&dylib).expect("hash go cdylib");
    write_manifest(&manifest, "go", &dylib, Some(&sum)).expect("write manifest");

    // The go plugin's `runner:` option is the only way a *generated* Go target
    // ever names a runner, so it is also the only way to reach this seam.
    ws.config(&format!(
        "{BASE_CONFIG}  - path: {}\n    options:\n      gotool: \"host\"\n      runner: \"//:runner\"\n",
        manifest.display()
    ))
    .expect("write config");

    // A `wrap` runner written by hand, which is the point of `runner.json` being
    // a plain artifact: no plugin is needed to produce one, so this test needs
    // neither devenv nor docker.
    //
    // The prefix is a program that deliberately does not exist. A `wrap` runner
    // makes its prefix head the program, so the driver's `go env GOROOT` probe
    // tries to exec *this* — and `hexecrunner::output` names what a runner
    // substituted, so the marker lands in the failure. Only reachable if the
    // rewrite crossed back from the host.
    //
    // No shell and no quoting on purpose: Starlark strips backslash escapes
    // inside a triple-quoted string, which silently turns an `exec "$@"` prefix
    // into malformed JSON.
    let runner_json = r#"{
  "version": 1,
  "fingerprint": "test:cdylib-seam",
  "runner": "wrap",
  "config": { "prefix": ["/heph-runner-reached-the-host"] }
}
"#;
    let (goos, goarch) = common::host_os_arch();
    // Both at the workspace root: `provider_state` applies to its own package and
    // descendants, and the Go package is `cmd/`, so a state in `pkg/` would not
    // reach it — the variant lookup walks *ancestors* within the module.
    ws.write(
        "BUILD",
        &format!(
            r#"target(
    name = "runner",
    driver = "textfile",
    text = """{runner_json}""",
    out = "runner.json",
)
provider_state(
    provider = "go",
    variants = {{"host": {{"goos": "{goos}", "goarch": "{goarch}"}}}},
)
"#
        ),
    )
    .expect("write BUILD");
    ws.write("go.mod", "module example.com/seam\n\ngo 1.21\n")
        .expect("write go.mod");
    ws.write("cmd/main.go", "package main\n\nfunc main() {}\n")
        .expect("write main.go");

    let out = ws.run(&dist, &["run", "//cmd:build@v=host"]).expect("run");
    let combined = describe(&out);

    // The failure this test exists for. Named separately so a regression reports
    // the cause rather than "the marker was missing".
    assert!(
        !combined.contains("no runner host is installed"),
        "the cdylib was not handed the host's runner registry — \
         `heph_plugin_set_runner_host` is the wiring that does it: {combined}"
    );
    // Only reachable if the rewrite crossed back: the driver in the cdylib built
    // a spec naming `go`, and what it actually tried to spawn was the host wrap
    // runner's prefix.
    assert!(
        combined.contains("/heph-runner-reached-the-host"),
        "a driver in the cdylib must spawn through the host's wrap runner: {combined}"
    );
}

/// **A cdylib driver can start a cold `session` runner.**
///
/// Plugins load on rayon workers, where there is no current tokio runtime. A
/// loader that probed `Handle::try_current()` there always got `Err` and handed
/// the plugin an *inline* runner host, so the host's `prepare` body ran on the
/// plugin worker that polled it. A `wrap` runner never notices (its `prepare`
/// touches no timer or IO), but a cold `session` start polls for the agent's
/// socket with a host `tokio::time::sleep` — off the host runtime that is a
/// panic, and a panic at the ABI seam is a non-unwinding abort. (The inline
/// loader passed this on darwin/arm64: the polling thread there happened to
/// carry the host runtime. The loader now passes the engine's handle so the
/// outcome no longer depends on which thread polls.)
///
/// Nothing in-process uses the runner first, so the session is genuinely cold
/// when the cdylib driver reaches it. The launch is a passthrough shell that
/// drops a marker, so the marker proves the session start ran to the spawn.
#[test]
fn a_cdylib_driver_starts_a_cold_session_runner() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("heph-go-plugin.json");
    let sum = sha256_file(&dylib).expect("hash go cdylib");
    write_manifest(&manifest, "go", &dylib, Some(&sum)).expect("write manifest");

    ws.config(&format!(
        "{BASE_CONFIG}  - path: {}\n    options:\n      gotool: \"host\"\n      runner: \"//:runner\"\n",
        manifest.display()
    ))
    .expect("write config");

    // `sh -c SCRIPT ARG0 ARGS…`: the runner appends the agent invocation, so the
    // heph binary lands in `$0` and its arguments in `$@`. Unquoted on purpose:
    // Starlark strips backslash escapes in a triple-quoted string, and the
    // temp paths involved carry no spaces.
    let marker = ws.root().join("session-launched");
    let runner_json = format!(
        r#"{{
  "version": 1,
  "fingerprint": "test:cold-session",
  "runner": "session",
  "config": {{ "launch": ["/bin/sh", "-c", "touch {} && exec $0 $@"] }}
}}
"#,
        marker.display()
    );
    let (goos, goarch) = common::host_os_arch();
    ws.write(
        "BUILD",
        &format!(
            r#"target(
    name = "runner",
    driver = "textfile",
    text = """{runner_json}""",
    out = "runner.json",
)
provider_state(
    provider = "go",
    variants = {{"host": {{"goos": "{goos}", "goarch": "{goarch}"}}}},
)
"#
        ),
    )
    .expect("write BUILD");
    ws.write("go.mod", "module example.com/seam\n\ngo 1.21\n")
        .expect("write go.mod");
    ws.write("cmd/main.go", "package main\n\nfunc main() {}\n")
        .expect("write main.go");

    // Whether Go is on the host is beside the point: the toolchain probe goes
    // through the runner either way, and that is the cold start under test.
    let out = ws.run(&dist, &["run", "//cmd:build@v=host"]).expect("run");
    let combined = describe(&out);

    assert!(
        out.status.code().is_some(),
        "heph died on a signal (an abort at the plugin seam): {combined}"
    );
    assert!(
        !combined.contains("there is no reactor running"),
        "the host's runner `prepare` ran off the host runtime: {combined}"
    );
    assert!(
        !combined.contains("panic in a function that cannot unwind"),
        "a panic crossed the plugin seam: {combined}"
    );
    assert!(
        marker.is_file(),
        "the cold session runner never launched: {combined}"
    );
}

/// **`gotool` naming a target, through the shipped cdylib.** The toolchain is
/// a `bash` target whose only output is `bin/go`, a launcher script that
/// `exec`s the host's Go: the shape of a hostbin or a nix wrapper. The managed
/// drivers find `go` by name in the tool's staged file list and read the
/// launcher's GOROOT from its probe target; `std:install`'s prelude asks the
/// launcher itself. A binary built and run proves `std:install`, `_golist`,
/// compile and link all took the launcher.
///
/// The in-process suite constructs the plugin directly, so the list the cdylib
/// reads came through the ABI only here; PR #767's bug lived in this seam.
/// Needs `go` on the host, which CI's devenv provides.
#[test]
fn gotool_target_launcher_builds() {
    let Some(host_go) = host_go() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "go is not on PATH: the devenv shell provides it, so this test is not running in it"
        );
        eprintln!("skipping: go not in PATH");
        return;
    };
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("heph-go-plugin.json");
    let sum = sha256_file(&dylib).expect("hash go cdylib");
    write_manifest(&manifest, "go", &dylib, Some(&sum)).expect("write manifest");
    ws.config(&format!(
        "{BASE_CONFIG}  - path: {}\n    options:\n      gotool: \"//tools:go\"\n",
        manifest.display()
    ))
    .expect("write config");

    let (goos, goarch) = common::host_os_arch();
    ws.write(
        "BUILD",
        &format!(
            "provider_state(\n    provider = \"go\",\n    variants = {{\"host\": {{\"goos\": \"{goos}\", \"goarch\": \"{goarch}\"}}}},\n)\n"
        ),
    )
    .expect("write BUILD");
    // No `support_files`, so the toolchain is a launcher (I1). Its bytes name
    // the host Go, so they key every Go target by it.
    ws.write(
        "tools/BUILD",
        &format!(
            r#"target(
    name = "go",
    driver = "bash",
    run = ["mkdir -p bin", "printf '#!/bin/sh\nexec \"%s\" \"$@\"\n' '{}' > bin/go", "chmod +x bin/go"],
    out = "bin/go",
)
"#,
            host_go.display()
        ),
    )
    .expect("write tools/BUILD");
    ws.write("go.mod", "module example.com/launcher\n\ngo 1.21\n")
        .expect("write go.mod");
    ws.write(
        "greet/greet.go",
        "package greet\n\nimport \"strings\"\n\nfunc Hello() string { return strings.ToUpper(\"built by the launcher\") }\n",
    )
    .expect("write greet.go");
    ws.write(
        "cmd/main.go",
        "package main\n\nimport (\n\t\"fmt\"\n\n\t\"example.com/launcher/greet\"\n)\n\nfunc main() { fmt.Print(greet.Hello()) }\n",
    )
    .expect("write main.go");

    let out_dir = tempfile::tempdir().expect("copy-out dir");
    let out_arg = out_dir.path().to_str().expect("utf-8 tempdir");
    let out = ws
        .run(&dist, &["run", "//cmd:build@v=host", "--copy-out", out_arg])
        .expect("run");
    let combined = describe(&out);
    assert!(out.status.success(), "the build failed: {combined}");

    let bins: Vec<_> = walk_files(out_dir.path());
    let [bin] = bins.as_slice() else {
        panic!("expected one output, the binary: {bins:?}\n{combined}");
    };
    let ran = std::process::Command::new(bin)
        .output()
        .unwrap_or_else(|e| panic!("run {}: {e}", bin.display()));
    assert!(ran.status.success(), "{}", describe(&ran));
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "BUILT BY THE LAUNCHER",
        "{combined}"
    );
}

/// **A dependency cycle through the shipped Go cdylib is reported.** `//p`'s
/// generated source needs `//b`, which imports `//p`; `//a`, which is built,
/// imports `//p` too. The plugin used to have `//b` wait, inside the cdylib,
/// for what it was working out for `//a`: the host saw nobody waiting, and the
/// run hung. `crates/plugingo-e2e/tests/shared_cell_cycle.rs` has the cases;
/// what only runs here is the plugin with statics of its own.
/// Needs `go` on the host, which CI's devenv provides.
#[test]
fn a_dependency_cycle_through_the_go_cdylib_is_reported() {
    let Some(host_go) = host_go() else {
        assert!(
            std::env::var_os("CI").is_none(),
            "go is not on PATH: the devenv shell provides it, so this test is not running in it"
        );
        eprintln!("skipping: go not in PATH");
        return;
    };
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let entry = dist.plugin_entry(ws.root(), "go").expect("go manifest");
    ws.config(&format!(
        "{BASE_CONFIG}{entry}    options:\n      gotool: \"//tools:go\"\n"
    ))
    .expect("write config");

    let (goos, goarch) = common::host_os_arch();
    let files = [
        (
            "BUILD",
            format!(
                "provider_state(\n    provider = \"go\",\n    variants = {{\"host\": {{\"goos\": \"{goos}\", \"goarch\": \"{goarch}\"}}}},\n)\n"
            ),
        ),
        (
            "tools/BUILD",
            format!(
                r#"target(
    name = "go",
    driver = "bash",
    run = ["mkdir -p bin", "printf '#!/bin/sh\nexec \"%s\" \"$@\"\n' '{}' > bin/go", "chmod +x bin/go"],
    out = "bin/go",
)
"#,
                host_go.display()
            ),
        ),
        (
            "p/BUILD",
            r#"provider_state(provider = "go", go_codegen_deps = ["//p:gen"])

target(
    name = "gen",
    driver = "bash",
    run = "echo package p > $OUT; echo const Gen = 1 >> $OUT",
    out = "gen.go",
    codegen = "copy",
    deps = ["//b:build_lib@v=host"],
)
"#
            .to_string(),
        ),
        ("go.mod", "module example.com/m\n\ngo 1.21\n".to_string()),
        ("p/p.go", "package p\n\nconst V = Gen\n".to_string()),
        (
            "a/a.go",
            "package a\n\nimport \"example.com/m/p\"\n\nconst V = p.V\n".to_string(),
        ),
        (
            "b/b.go",
            "package b\n\nimport \"example.com/m/p\"\n\nconst V = p.V\n".to_string(),
        ),
    ];
    for (path, contents) in &files {
        ws.write(path, contents)
            .unwrap_or_else(|e| panic!("write {path}: {e:#}"));
    }

    let out = ws
        .run(&dist, &["run", "//a:build_lib@v=host"])
        .expect("the run ends");
    let combined = describe(&out);
    assert!(!out.status.success(), "a cycle cannot build: {combined}");
    assert!(
        combined.contains("cyclic dependency detected"),
        "the cycle was not reported: {combined}"
    );
}

/// The host's `go`, as an absolute path into its GOROOT, or `None` without one.
fn host_go() -> Option<std::path::PathBuf> {
    let out = std::process::Command::new("go")
        .args(["env", "GOROOT"])
        .output()
        .ok()?;
    let root = String::from_utf8(out.stdout).ok()?;
    let go = std::path::Path::new(root.trim()).join("bin/go");
    (out.status.success() && go.is_file()).then_some(go)
}

/// Every file under `dir`, recursively.
fn walk_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

/// (Re)write `ws`'s config to enable the shipped `gh` cdylib with `options`
/// (YAML lines already indented under the entry's `options:`, or empty).
fn configure_gh(ws: &Workspace, dist: &Dist, options: &str) {
    let dylib = dist.plugin("gh");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("heph-gh-plugin.json");
    let sum = sha256_file(&dylib).expect("hash gh cdylib");
    write_manifest(&manifest, "gh", &dylib, Some(&sum)).expect("write manifest");

    let options = if options.is_empty() {
        String::new()
    } else {
        format!("    options:\n{options}")
    };
    ws.config(&format!(
        "{BASE_CONFIG}  - path: {}\n{options}",
        manifest.display()
    ))
    .expect("write config");
}

/// The `options:` lines for the gh plugin: `top` (top-level lines, already
/// indented, or empty) and, `hook_enabled`, a `hook:` map turning the hook on.
/// Disabled is no `hook:` at all, the default.
fn gh_options(top: &str, hook_enabled: bool) -> String {
    if hook_enabled {
        format!("{top}      hook:\n        enable: true\n")
    } else {
        top.to_string()
    }
}

/// `heph <args>` in a controlled GitHub Actions environment: every
/// `GITHUB_*`/`RUNNER_*` variable of the test's own environment is removed (on
/// a CI runner they would point the hook at the real job's summary and token),
/// then `GITHUB_ACTIONS=true` with [`step_summary`] as the step summary. Set
/// on the child only, never on this process. Whether the hook exists is the
/// config's `hook.enable`, never this environment.
fn run_gh(ws: &Workspace, dist: &Dist, args: &[&str]) -> Output {
    let mut cmd = ws.cmd(dist, args);
    for (key, _) in std::env::vars_os() {
        let actions = key
            .to_str()
            .is_some_and(|k| k.starts_with("GITHUB_") || k.starts_with("RUNNER_"));
        if actions {
            cmd.env_remove(&key);
        }
    }
    cmd.env("GITHUB_ACTIONS", "true")
        .env("GITHUB_STEP_SUMMARY", step_summary(ws));
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn heph");
    wait_output(child, RUN_DEADLINE).expect("heph ran")
}

/// The `$GITHUB_STEP_SUMMARY` [`run_gh`] points the hook at.
fn step_summary(ws: &Workspace) -> std::path::PathBuf {
    ws.root().join("step-summary.md")
}

/// The driver of `addr`'s spec, from `heph inspect spec` (which does not build).
fn spec_driver(ws: &Workspace, dist: &Dist, addr: &str) -> String {
    let out = run_gh(ws, dist, &["inspect", "spec", addr]);
    assert!(out.status.success(), "{addr}: {}", describe(&out));
    let driver = serde_json::from_slice::<serde_json::Value>(&out.stdout)
        .ok()
        .and_then(|out| Some(out.get("spec")?.get("driver")?.as_str()?.to_string()));
    assert!(
        driver.is_some(),
        "{addr}: no driver in the spec: {}",
        describe(&out)
    );
    driver.unwrap_or_default()
}

/// The second shipped cdylib, exporting a hook, a function and drivers rather
/// than a provider — different export kinds over the same seam, so a loader
/// that only handles providers fails here and nowhere else.
///
/// `heph.gh.release_asset` is called across the seam and its declarations come
/// back: `inspect spec` resolves the declared targets without building, so no
/// network is needed. The extract it declares is the host's builtin
/// `archive.extract`, not the cdylib's, and the release binary must have it:
/// it unpacks an archive built offline by the builtin coreutils' `tar`, with
/// the gh cdylib loaded. Both with the hook
/// enabled (`hook: {enable: true}`, when it writes the step summary at the end
/// of the run) and without (when it writes nothing, though `GITHUB_ACTIONS`
/// is `true`).
#[test]
fn shipped_gh_cdylib_loads() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        "target(name = \"ok\", driver = \"bash\", run = \"echo e2e-ok\", cache = False)\n",
    )
    .expect("write BUILD");
    ws.write(
        "rel/BUILD",
        r#"
heph.gh.release_asset(
    name = "tool",
    repo = "o/r",
    tag = "v1",
    asset = "t.tar.gz",
    extract = True,
)
"#,
    )
    .expect("write BUILD");
    let marker = ws.root().join("hello.txt");
    ws.write(
        "ex/BUILD",
        &format!(
            r#"
target(
    name = "archive",
    driver = "bash",
    run = "mkdir -p d/bin && printf 'hello from the archive\n' > d/bin/hello && chmod +x d/bin/hello && tar -czf t.tar.gz -C d bin",
    out = "t.tar.gz",
)

target(
    name = "unpacked",
    driver = "archive.extract",
    src = ":archive",
    format = "tar.gz",
)

target(
    name = "check",
    driver = "bash",
    deps = [":unpacked"],
    run = "test -x unpacked/bin/hello && cat unpacked/bin/hello > {marker}",
    out = [],
    cache = False,
)
"#,
            marker = marker.display()
        ),
    )
    .expect("write BUILD");

    for hook in [false, true] {
        configure_gh(&ws, &dist, &gh_options("", hook));
        // A query still resolving the workspace graph means the plugin (and,
        // enabled, its hook) registered and the engine came up with it
        // attached. Subtree selection needs `-e`: a bare positional argument
        // is parsed strictly as an address.
        let out = run_gh(&ws, &dist, &["query", "-e", "//pkg/..."]);
        assert!(out.status.success(), "{}", describe(&out));
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("//pkg:ok"),
            "{}",
            describe(&out)
        );

        assert_eq!(
            spec_driver(&ws, &dist, "//rel:tool"),
            "archive.extract",
            "hook={hook}"
        );
        assert_eq!(
            spec_driver(&ws, &dist, "//rel:tool_archive"),
            "http_fetch",
            "hook={hook}"
        );

        for stale in [&marker, &step_summary(&ws)] {
            if stale.exists() {
                std::fs::remove_file(stale).expect("remove the previous run's file");
            }
        }
        let out = run_gh(&ws, &dist, &["run", "//ex:check"]);
        assert!(out.status.success(), "{}", describe(&out));
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap_or_default(),
            "hello from the archive\n",
            "hook={hook}: {}",
            describe(&out)
        );
        // `hook.enable` alone decides whether the hook reports, across the
        // seam: `GITHUB_ACTIONS=true` on its own builds none.
        assert_eq!(
            step_summary(&ws).is_file(),
            hook,
            "hook={hook}: {}",
            describe(&out)
        );
    }
}

/// A misused `release_asset` call fails the command with the function's
/// message, as an exit code: the error crosses the seam as a value, not as a
/// panic that would abort the host.
#[test]
fn shipped_gh_cdylib_reports_a_misused_call() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "bad/BUILD",
        r#"
heph.gh.release_asset(
    name = "tool",
    repo = "o/r",
    tag = "v1",
    asset = "t.tar.gz",
    include = "tool",
)
"#,
    )
    .expect("write BUILD");

    for hook in [false, true] {
        configure_gh(&ws, &dist, &gh_options("", hook));
        let out = run_gh(&ws, &dist, &["inspect", "spec", "//bad:tool"]);
        assert!(
            out.status.code().is_some(),
            "heph died on a signal: {}",
            describe(&out)
        );
        assert!(!out.status.success(), "{}", describe(&out));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("apply only with `extract = True`"),
            "hook={hook}: {}",
            describe(&out)
        );
    }
}

/// G8 across the seam: the gh cdylib's credential declaration, decoded when it
/// loads, registers the identity-token provider `gh.actions` and the CI
/// detector `gh.actions` (the plugin declares the local name, the host names
/// it) in the host. In-process tests hand the host the declaration directly,
/// so only here does it cross the ABI.
///
/// `heph auth explain --json` walks a chain naming both, without acquiring:
/// `heph.auth.oidc("gh.actions")` evaluates to gh's Actions token request
/// (skipped, since no token endpoint is set), and the `ci:gh.actions`
/// source below it applies in a job and is skipped outside one, by the
/// detector's own rule. A provider gh does not declare is refused at
/// evaluation, naming `gh.actions` among the providers there are.
#[test]
fn shipped_gh_cdylib_registers_its_identity_token_provider_and_ci_detector() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "auth/BUILD",
        r#"target(name = "t", driver = "auth.credential",
       sources = [
           heph.auth.oidc("gh.actions", audience = "x",
                          present = {"env": {"T": "${id_token}"}}),
           heph.auth.env(["HEPH_BIN_E2E_GH_CI"], when = "ci:gh.actions"),
       ],
       present = {"env": {"T": "${heph_bin_e2e_gh_ci}"}})
"#,
    )
    .expect("write BUILD");
    ws.write(
        "nope/BUILD",
        r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.oidc("gh.nope", audience = "x")],
       present = {"env": {"T": "${id_token}"}})
"#,
    )
    .expect("write BUILD");
    configure_gh(&ws, &dist, "");

    // The walk under `GITHUB_ACTIONS=<actions>`, with no Actions token
    // endpoint whatever the runner running this test sets.
    let explain = |actions: &str| -> Vec<serde_json::Value> {
        let mut cmd = ws.cmd(&dist, &["auth", "explain", "--json", "//auth:t"]);
        for (key, _) in std::env::vars_os() {
            let job = key.to_str().is_some_and(|k| {
                k.starts_with("GITHUB_") || k.starts_with("RUNNER_") || k.starts_with("ACTIONS_")
            });
            if job {
                cmd.env_remove(&key);
            }
        }
        cmd.env("GITHUB_ACTIONS", actions)
            .env("HEPH_BIN_E2E_GH_CI", "from-the-env");
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn heph");
        let out = wait_output(child, RUN_DEADLINE).expect("heph ran");
        assert!(out.status.success(), "{}", describe(&out));
        let view: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("explain --json: {e}: {}", describe(&out)));
        view.get("sources")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_else(|| panic!("no sources: {}", describe(&out)))
    };
    let field = |s: &serde_json::Value, k: &str| s.get(k).cloned().unwrap_or_default();

    let job = explain("true");
    assert_eq!(job.len(), 2, "{job:?}");
    assert_eq!(
        field(&job[0], "source"),
        "http($ACTIONS_ID_TOKEN_REQUEST_URL&audience=x)",
        "gh.actions is gh's token request: {job:?}"
    );
    assert_eq!(field(&job[0], "chosen"), false, "{job:?}");
    assert_eq!(field(&job[1], "chosen"), true, "in a job: {job:?}");

    let off = explain("false");
    assert_eq!(field(&off[1], "chosen"), false, "{off:?}");
    assert!(
        field(&off[1], "skipped")
            .as_str()
            .is_some_and(|r| r.contains("not running in gh.actions")),
        "the detector's rule: {off:?}"
    );

    let out = ws
        .run(&dist, &["inspect", "spec", "//nope:t"])
        .expect("heph ran");
    assert!(!out.status.success(), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    for want in [
        "plugin `gh` declares no identity-token provider `gh.nope`",
        "The providers are auth.generic, gh.actions;",
    ] {
        assert!(
            stderr.contains(want),
            "{want:?} missing: {}",
            describe(&out)
        );
    }
}

/// With `credentials`, `release_asset` declares the API lookup, the
/// `gh.asset_url` driver that reads it, and the asset fetch, all across the
/// seam. Resolved by `inspect spec`, so neither the token nor the network is
/// touched.
#[test]
fn shipped_gh_cdylib_declares_a_private_asset() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "priv/BUILD",
        r#"
target(
    name    = "github",
    driver  = "auth.credential",
    sources = [heph.auth.env(["GITHUB_TOKEN"])],
    present = heph.auth.netrc(["api.github.com"],
                              login = "x-access-token", password = "${github_token}"),
)

heph.gh.release_asset(
    name = "tool",
    repo = "o/r",
    tag = "v1",
    asset = "t.tar.gz",
    extract = True,
    credentials = [":github"],
)
"#,
    )
    .expect("write BUILD");

    for hook in [false, true] {
        configure_gh(&ws, &dist, &gh_options("", hook));
        for (addr, driver) in [
            ("//priv:tool", "archive.extract"),
            ("//priv:tool_archive", "http_fetch"),
            ("//priv:tool_url", "gh.asset_url"),
            ("//priv:tool_release", "http_fetch"),
        ] {
            assert_eq!(spec_driver(&ws, &dist, addr), driver, "{addr}, hook={hook}");
        }
    }
}

/// The shipped gh cdylib registers `gh.app_token` and runs it on its own
/// runtime: the source reads the key's variable through the host, and its
/// refusal of one that holds no key comes back across the seam without the
/// value. No request is made. Unset, the source is skipped by name.
#[test]
fn shipped_gh_cdylib_runs_its_app_token_source() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "app/BUILD",
        r#"
target(
    name    = "github",
    driver  = "auth.credential",
    sources = [heph.gh.app_token(app_id = "1", private_key_env = "HEPH_BIN_E2E_APP_KEY",
                                 owner = "acme", api_url = "http://127.0.0.1:9")],
    present = heph.gh.netrc(),
)
target(name = "t", driver = "bash", run = ["true"], cache = False, credentials = [":github"])
"#,
    )
    .expect("write BUILD");
    configure_gh(&ws, &dist, "");

    for (key, want) in [
        (
            Some("hunter2"),
            "`HEPH_BIN_E2E_APP_KEY` holds no PEM private key",
        ),
        (None, "HEPH_BIN_E2E_APP_KEY unset"),
    ] {
        let mut cmd = ws.cmd(&dist, &["run", "//app:t"]);
        match key {
            Some(v) => cmd.env("HEPH_BIN_E2E_APP_KEY", v),
            None => cmd.env_remove("HEPH_BIN_E2E_APP_KEY"),
        };
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn heph");
        let out = wait_output(child, RUN_DEADLINE).expect("heph ran");
        let text = describe(&out);
        assert!(!out.status.success(), "{text}");
        // The report wraps to a width, so compare without its line breaks.
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains(want), "no {want:?} in: {text}");
        assert!(!text.contains("hunter2"), "{text}");
    }
}

/// A bad plugin option does not fail the gh plugin's load: its create stands
/// a hook in for the one the options configure rather than returning an error,
/// which would fail the load (exit 1, see
/// [`cdylib_create_error_fails_load_exit_1`]). The plugin loads, the build resolves, and the hook that stands in for the
/// one that could not be configured logs the option as an unknown key once a
/// build sends it an event. A
/// `serverUrl` (the server is `release_asset`'s `server_url` argument, not an
/// option), with the hook on and off, and a hook option left at the top level.
/// `release_asset` reads no option, so it still declares its targets; a bad
/// `server_url` argument fails that call, naming the argument.
#[test]
fn shipped_gh_cdylib_survives_a_bad_option() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        "target(name = \"ok\", driver = \"bash\", run = \"echo e2e-ok\", cache = False)\n",
    )
    .expect("write BUILD");
    ws.write(
        "rel/BUILD",
        r#"
heph.gh.release_asset(name = "tool", repo = "o/r", tag = "v1", asset = "t.tar.gz")
"#,
    )
    .expect("write BUILD");
    ws.write(
        "badserver/BUILD",
        r#"
heph.gh.release_asset(
    name = "tool",
    repo = "o/r",
    tag = "v1",
    asset = "t.tar.gz",
    server_url = "github.com",
)
"#,
    )
    .expect("write BUILD");

    let server = "      serverUrl: \"https://ghe.example\"\n";
    for (options, wants) in [
        (gh_options(server, false), "unknown field `serverUrl`"),
        (gh_options(server, true), "unknown field `serverUrl`"),
        (
            "      refreshSecs: 30\n".to_string(),
            "unknown field `refreshSecs`",
        ),
    ] {
        configure_gh(&ws, &dist, &options);
        let out = run_gh(&ws, &dist, &["query", "-e", "//pkg/..."]);
        assert!(
            out.status.code().is_some(),
            "heph died on a signal: {}",
            describe(&out)
        );
        assert!(out.status.success(), "{}", describe(&out));
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("//pkg:ok"),
            "{}",
            describe(&out)
        );

        // The stand-in hook logs on the build's first event, so it is a build
        // (not a query, which sends hooks none) that names the bad key.
        let out = run_gh(&ws, &dist, &["run", "//pkg:ok"]);
        assert!(
            out.status.code().is_some(),
            "heph died on a signal: {}",
            describe(&out)
        );
        assert!(out.status.success(), "{}", describe(&out));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(wants),
            "{options}: {}",
            describe(&out)
        );

        assert_eq!(
            spec_driver(&ws, &dist, "//rel:tool"),
            "http_fetch",
            "{options}"
        );

        let out = run_gh(&ws, &dist, &["inspect", "spec", "//badserver:tool"]);
        assert!(
            out.status.code().is_some(),
            "heph died on a signal: {}",
            describe(&out)
        );
        assert!(!out.status.success(), "{}", describe(&out));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("`server_url` \"github.com\""),
            "{options}: {}",
            describe(&out)
        );
    }
}

/// The spawn-at-the-seam host mirror, across a REAL cdylib: the go provider's
/// `list` calls back into the engine executor (`states_under`, the module
/// variant universe) from a plugin-runtime worker. In-process tests
/// structurally cannot cover this — host and plugin share one tokio image
/// there, so the callback body always finds a runtime to run on. Here the
/// callback future is built by the host binary and polled by the plugin's own
/// workers: exactly the asymmetry that panics ("no reactor running") and then
/// aborts at the extern seam if the host side does not spawn the body onto the
/// engine runtime.
///
/// The fixture mirrors plugingo-e2e's `variant_sibling`: the `release` variant
/// is declared ONLY at `//cmd`, so it is absent from `//lib`'s ancestry and
/// `//lib:build_lib@v=release` can be listed only if the module universe came
/// back through the `states_under` callback — the assertion cannot pass
/// vacuously. `gotool: host` + query-only keeps the fixture offline: listing
/// runs no toolchain.
#[test]
fn shipped_go_cdylib_list_calls_back_states_under_across_the_seam() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("heph-go-plugin.json");
    let sum = sha256_file(&dylib).expect("hash go cdylib");
    write_manifest(&manifest, "go", &dylib, Some(&sum)).expect("write manifest");

    ws.config(&format!(
        "{BASE_CONFIG}  - path: {}\n    options:\n      gotool: \"host\"\n",
        manifest.display()
    ))
    .expect("write config");

    ws.write("go.mod", "module example.com/seam\n\ngo 1.21\n")
        .expect("write go.mod");
    ws.write(
        "lib/lib.go",
        "package lib\n\nfunc Greet() string { return \"hi\" }\n",
    )
    .expect("write lib.go");
    ws.write("cmd/main.go", "package main\n\nfunc main() {}\n")
        .expect("write main.go");
    ws.write(
        "cmd/BUILD",
        "provider_state(\n    provider = \"go\",\n    variants = {\"release\": {\"goos\": \"linux\", \"goarch\": \"amd64\"}},\n)\n",
    )
    .expect("write BUILD");

    // `--candidates`: the listing is what crosses the seam, and confirming a
    // match would run `go list`.
    let out = ws
        .run(&dist, &["query", "--candidates", "-e", "//lib/..."])
        .expect("run");
    assert!(out.status.success(), "{}", describe(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("//lib:build_lib@v=release"),
        "the sibling-declared variant must come back through the plugin's \
         states_under callback across the seam: {}",
        describe(&out)
    );
}

/// `states_at` across a REAL cdylib: a std target is built with the variant its
/// `vp` package declares, read from that package's BUILD file alone, so a
/// broken one below it does not fail it. The plugin asks for one package only
/// when the host's create config announced it can, a bit no in-process test
/// sends through a real create: without it the plugin asks for the subtree, and
/// this fails with the broken file's error.
#[test]
fn shipped_go_cdylib_reads_a_pinned_variant_beside_a_broken_build_file() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let entry = dist.plugin_entry(ws.root(), "go").expect("go manifest");
    ws.config(&format!(
        "{BASE_CONFIG}{entry}    options:\n      gotool: \"host\"\n"
    ))
    .expect("write config");
    ws.write("big/go.mod", "module example.com/big\n\ngo 1.21\n")
        .expect("write go.mod");
    ws.write(
        "big/BUILD",
        "provider_state(\n    provider = \"go\",\n    variants = {\"cross\": {\"goos\": \"linux\", \"goarch\": \"amd64\"}},\n)\n",
    )
    .expect("write BUILD");
    ws.write("big/unrelated/BUILD", "fail(\"unrelated package\")\n")
        .expect("write broken BUILD");

    let spec = |addr: &str| ws.run(&dist, &["inspect", "spec", addr]).expect("run");

    // The control: that BUILD file does fail whatever evaluates it.
    let out = spec("//big/unrelated:x");
    assert!(!out.status.success(), "{}", describe(&out));
    assert!(
        describe(&out).contains("unrelated package"),
        "{}",
        describe(&out)
    );

    let out = spec("//@heph/go/std/errors:build_lib@v=cross,vp=big");
    assert!(out.status.success(), "{}", describe(&out));

    // The variant did come from `big`: a name it does not declare is the error
    // that says so.
    let out = spec("//@heph/go/std/errors:build_lib@v=nope,vp=big");
    assert!(!out.status.success(), "{}", describe(&out));
    assert!(
        describe(&out).contains("`nope` is not declared at package `big`"),
        "{}",
        describe(&out)
    );
}

/// Listed facts cross the REAL cdylib seam: the go plugin's `list` carries
/// each entry's driver, and the host decides `driver(...)` from it without a
/// single `get`. `get` of any go target runs `_golist`, which needs `go`; the
/// only `go` on `PATH` here is a stub that fails, so a run that resolved even
/// one spec would fail. `driver("nonexistent")` must therefore come back
/// empty and green (a listed No is never resolved), and
/// `--candidates` with `driver(go.compile)` must name the lib's compile —
/// both decided from the listing alone.
#[cfg(unix)]
#[test]
fn shipped_go_cdylib_listed_facts_decide_without_get() {
    use std::os::unix::fs::PermissionsExt;

    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("heph-go-plugin.json");
    let sum = sha256_file(&dylib).expect("hash go cdylib");
    write_manifest(&manifest, "go", &dylib, Some(&sum)).expect("write manifest");
    ws.config(&format!(
        "{BASE_CONFIG}  - path: {}\n    options:\n      gotool: \"host\"\n",
        manifest.display()
    ))
    .expect("write config");
    ws.write("go.mod", "module example.com/facts\n\ngo 1.21\n")
        .expect("write go.mod");
    ws.write(
        "lib/lib.go",
        "package lib\n\nfunc Greet() string { return \"hi\" }\n",
    )
    .expect("write lib.go");
    // `gotool: host` lists nothing without a declared variant.
    ws.write(
        "cmd/BUILD",
        "provider_state(\n    provider = \"go\",\n    variants = {\"release\": {\"goos\": \"linux\", \"goarch\": \"amd64\"}},\n)\n",
    )
    .expect("write BUILD");

    let stub = tempfile::tempdir().expect("stub dir");
    let go = stub.path().join("go");
    std::fs::write(&go, "#!/bin/sh\necho 'stub go: must not run' >&2\nexit 1\n")
        .expect("write stub go");
    std::fs::set_permissions(&go, std::fs::Permissions::from_mode(0o755)).expect("chmod stub go");
    let path = match std::env::var_os("PATH") {
        Some(p) => {
            let mut dirs = vec![stub.path().to_path_buf()];
            dirs.extend(std::env::split_paths(&p));
            std::env::join_paths(dirs).expect("join PATH")
        }
        None => stub.path().as_os_str().to_owned(),
    };
    let query_flags = |flags: &[&str], expr: &str, kill_switch: &str| {
        let mut args = vec!["query"];
        args.extend_from_slice(flags);
        args.extend(["-e", expr]);
        ws.cmd(&dist, &args)
            .env("PATH", &path)
            .env("HEPH_NO_LISTED_FACTS", kill_switch)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run")
    };
    let query_with = |expr: &str, kill_switch: &str| query_flags(&[], expr, kill_switch);
    let query = |expr: &str| query_with(expr, "");

    // The control: resolving the specs runs `_golist`, so the stub fails it.
    let out = query_with(r#"//lib/... && driver("nonexistent")"#, "1");
    assert!(
        !out.status.success(),
        "with listed facts off, the stub `go` must fail the walk: {}",
        describe(&out)
    );

    let out = query(r#"//lib/... && driver("nonexistent")"#);
    assert!(out.status.success(), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "{}",
        describe(&out)
    );

    // A listed Yes is confirmed by default, which would run the stub; the
    // listing alone is `--candidates`.
    let out = query_flags(&["--candidates"], "//lib/... && driver(go.compile)", "");
    assert!(out.status.success(), "{}", describe(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(
        lines == ["//lib:build_lib@v=release,vp=cmd"],
        "only the lib's compile is a go.compile target: {}",
        describe(&out)
    );
}

/// **A shipped plugin whose create fails fails the load, exit 1, with the
/// reason** (ABI 0.22.0). Before, the go plugin logged the error and aborted:
/// the log line was the only diagnostic, and only if the host had installed
/// its log sink before calling `create`. Now the error crosses in
/// `PluginComponents.meta` and is the run's error.
///
/// The shipped go plugin fails construction deterministically given a
/// malformed `walk_db` option (it decodes as a `PathBuf`; a YAML sequence
/// can't deserialize into one) — no purpose-built test hook needed.
#[test]
fn plugin_construction_failure_fails_the_load_exit_1() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("heph-go-plugin.json");
    let sum = sha256_file(&dylib).expect("hash go cdylib");
    write_manifest(&manifest, "go", &dylib, Some(&sum)).expect("write manifest");

    ws.config(&format!(
        "{BASE_CONFIG}  - path: {}\n    options:\n      walk_db: [1, 2, 3]\n",
        manifest.display()
    ))
    .expect("write config");

    let out = ws.run(&dist, &["inspect", "functions"]).expect("run");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("plugin \"go\" failed to create") && stderr.contains("walk_db"),
        "the create error must be the run's error: {}",
        describe(&out)
    );
}

/// A plugin's log line is selected by `HEPH_LOG` under the plugin's own target,
/// through the real seam: the host's filter handed to the cdylib
/// (`heph_plugin_set_log_filter`) and the line coming back over the log sink. The
/// host used to re-emit every plugin event as `heph::plugin`, so neither
/// directive below reached it.
///
/// The line is logged during the cdylib's create (`HEPH_TEST_PLUGIN_FAULT=
/// create_log`), so the test also pins the load order: the host installs its
/// log sink and filter before it calls `heph_plugin_create`, or the line is
/// dropped and the first assertion fails.
#[test]
fn plugin_log_is_filtered_by_its_own_target() {
    let dist = Dist::locate();
    let ws = entrypoint_workspace(&dist, "");

    let run_with = |var: &str, filter: &str| {
        let out = ws
            .cmd(&dist, &["inspect", "functions"])
            .env_remove("HEPH_LOG")
            .env_remove("RUST_LOG")
            .env(var, filter)
            .env("HEPH_TEST_PLUGIN_FAULT", "create_log")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run");
        let logged = String::from_utf8_lossy(&out.stderr).contains("fault: create logged");
        (logged, describe(&out))
    };

    let (logged, out) = run_with("HEPH_LOG", "off,plugin_entrypoint_test_cdylib=warn");
    assert!(
        logged,
        "everything off but the plugin's own crate: its line must show: {out}"
    );
    let (logged, out) = run_with("HEPH_LOG", "warn,plugin_entrypoint_test_cdylib=off");
    assert!(
        !logged,
        "the plugin's own crate turned off: its line must not show: {out}"
    );
    // heph reads `HEPH_LOG` only: a `RUST_LOG` meant for another tool must not
    // turn heph's logging off, so the default filter still shows the warning.
    let (logged, out) = run_with("RUST_LOG", "off");
    assert!(logged, "RUST_LOG must not configure heph: {out}");
}

/// The checksum in the manifest is the supply-chain guard on a dylib that is
/// about to be mapped into the process with full privileges. It must reject,
/// loudly, before loading. Nothing about this path exists in a linked test —
/// there is no manifest and no artifact to verify.
#[test]
fn manifest_checksum_mismatch_is_rejected() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");

    let manifest = ws.root().join("heph-go-plugin.json");
    let wrong = format!("sha256:{}", "0".repeat(64));
    write_manifest(&manifest, "go", &dylib, Some(&wrong)).expect("write manifest");

    ws.config(&format!(
        "{BASE_CONFIG}  - path: {}\n    options:\n      gotool: \"host\"\n",
        manifest.display()
    ))
    .expect("write config");

    let out = ws.run(&dist, &["inspect", "functions"]).expect("run");
    assert!(
        !out.status.success(),
        "loaded a cdylib whose checksum did not match: {}",
        describe(&out)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("checksum"),
        "rejection did not say why: {}",
        describe(&out)
    );
}

/// The oci cdylib, exercised through `inspect def` — which makes the host call
/// the plugin's `parse` across the seam.
///
/// `parse` is where `docker_build` asks buildx for its default platform, i.e. where
/// it shells out. A cdylib's statically-linked tokio is a *different instance*
/// from the host's, and the future the host polls carries none of it, so a
/// reactor touch there panics — and a panic across the ABI seam is a
/// non-unwinding abort that kills `heph` outright, with a backtrace instead of
/// an error. That is invisible to every in-process test: they run on the host's
/// runtime, where the reactor is right there.
///
/// So the assertion is not "the target parses" — without docker it cannot, and
/// that is fine. It is that the process came back at all, with a diagnosable
/// error rather than a SIGABRT.
#[test]
fn shipped_oci_cdylib_parses_across_the_abi_without_aborting() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("oci");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("heph-oci-plugin.json");
    let sum = sha256_file(&dylib).expect("hash oci cdylib");
    write_manifest(&manifest, "oci", &dylib, Some(&sum)).expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");

    // `platforms` is left unset on purpose: that is the branch that probes the
    // builder, and therefore the branch that shells out from `parse`.
    ws.write(
        "pkg/BUILD",
        "target(name = \"df\", driver = \"bash\", run = \"echo 'FROM scratch' > $OUT\", \
         out = \"Dockerfile\")\n\
         target(name = \"img\", driver = \"oci.docker_build\", context = [\":df\"])\n",
    )
    .expect("write BUILD");

    let out = ws
        .run(&dist, &["inspect", "def", "//pkg:img"])
        .expect("run");

    // A non-unwinding abort leaves no exit code (killed by SIGABRT) and prints
    // the panic banner. Either is the failure this test exists to catch.
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.code().is_some(),
        "heph was killed by a signal — the plugin panicked across the ABI seam: {}",
        describe(&out)
    );
    assert!(
        !combined.contains("panic in a function that cannot unwind")
            && !combined.contains("there is no reactor running"),
        "plugin `parse` touched the reactor on the host's poll: {}",
        describe(&out)
    );

    // With a builder present the def resolves; without one the probe fails and
    // heph says so. Both are a working seam — an abort is not.
    assert!(
        out.status.success() || combined.contains("docker"),
        "expected a def or a docker-shaped failure, got: {}",
        describe(&out)
    );
}

/// The devenv cdylib loads across the ABI and its driver is reachable.
///
/// Every other shipped cdylib has a load test here; without this one the devenv
/// plugin would be the one artifact heph publishes whose `dlopen` nothing
/// proves — and a cdylib whose entries do not match the host's shows only at
/// load.
///
/// Deliberately does not run a `devenv.runner` target: that needs `devenv` and
/// a nix evaluation, which is what `crates/e2e/tests/devenv_runner.rs` covers
/// behind an opt-in. What is asserted here is what only the shipped artifact
/// can answer — that the library maps, the create entry's type report matches,
/// and the driver it exports is registered under the name a BUILD file uses.
#[test]
fn shipped_devenv_cdylib_loads_and_registers_its_driver() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("devenv");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("heph-devenv-plugin.json");
    let sum = sha256_file(&dylib).expect("hash devenv cdylib");
    write_manifest(&manifest, "devenv", &dylib, Some(&sum)).expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");

    ws.write(
        "pkg/BUILD",
        "target(name = \"runner\", driver = \"devenv.runner\", mode = \"wrap\")\n",
    )
    .expect("write BUILD");

    // `inspect def` parses the target without executing it, so this reaches the
    // driver across the seam and stops short of running devenv.
    let out = ws
        .run(&dist, &["inspect", "def", "//pkg:runner"])
        .expect("run");

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.code().is_some(),
        "heph was killed by a signal — the plugin panicked across the ABI seam: {}",
        describe(&out)
    );
    assert!(
        !combined.contains("driver not found"),
        "the devenv plugin loaded but did not register `devenv.runner`: {}",
        describe(&out)
    );
    assert!(
        out.status.success(),
        "parsing a devenv.runner target should succeed: {}",
        describe(&out)
    );
}

/// The cloud cdylibs (credential presenters, and the `s3://`/`gs://`/`az://`
/// cache backends) export no driver, so nothing above reaches them. Each
/// shipped one maps, passes its ABI check and builds its components when a
/// workspace configures it, and a target still runs beside it. The backends
/// themselves are driven across the seam by the cache tests.
#[test]
fn shipped_cloud_cdylibs_load() {
    let dist = Dist::locate();
    for plugin in ["aws", "gcp", "k8s", "azure"] {
        let ws = Workspace::new().expect("workspace");
        let entry = dist.plugin_entry(ws.root(), plugin).expect("plugin entry");
        ws.config(&format!("{BASE_CONFIG}{entry}"))
            .expect("write config");
        ws.write(
            "pkg/BUILD",
            "target(name = \"t\", driver = \"bash\", run = \"printf ok > $OUT\", out = \"o\")\n",
        )
        .expect("write BUILD");
        let out = ws.run(&dist, &["run", "//pkg:t"]).expect("run");
        assert!(
            out.status.success(),
            "a workspace configuring the shipped `{plugin}` cdylib must run: {}",
            describe(&out)
        );
    }
}

/// Load a shipped cdylib under manifest name `name`, with `options` (YAML
/// lines under `options:`, already indented, or empty).
fn load_as(ws: &Workspace, dist: &Dist, plugin: &str, name: &str, options: &str) {
    let dylib = dist.plugin(plugin);
    assert!(dylib.is_file(), "missing {}", dylib.display());
    let manifest = ws.root().join(format!("heph-{plugin}-plugin.json"));
    let sum = sha256_file(&dylib).expect("hash cdylib");
    write_manifest(&manifest, name, &dylib, Some(&sum)).expect("write manifest");
    let options = if options.is_empty() {
        String::new()
    } else {
        format!("    options:\n{options}")
    };
    ws.config(&format!(
        "{BASE_CONFIG}  - path: {}\n{options}",
        manifest.display()
    ))
    .expect("write config");
}

const GO_OPTIONS: &str = "      gotool: \"host\"\n";

/// **A cdylib's namespace is its manifest's `name`.** The binary reports
/// none: the same go cdylib loaded as `go` answers `heph.go.*`, and loaded as
/// `gopher` answers `heph.gopher.*`. A manifest name that is not a valid
/// `heph.<name>` segment fails the load, naming the name, the rule and the
/// manifest.
#[test]
fn cdylib_namespace_is_its_manifest_name() {
    let dist = Dist::locate();
    for name in ["go", "gopher"] {
        let ws = Workspace::new().expect("workspace");
        load_as(&ws, &dist, "go", name, GO_OPTIONS);
        let out = ws.run(&dist, &["inspect", "functions"]).expect("run");
        assert!(out.status.success(), "{}", describe(&out));
        let stdout = String::from_utf8_lossy(&out.stdout);
        let build_addr: Vec<&str> = stdout
            .lines()
            .filter(|l| l.contains("build_addr("))
            .collect();
        assert_eq!(
            build_addr.len(),
            1,
            "one build_addr, under the manifest name {name}: {}",
            describe(&out)
        );
        assert!(
            build_addr[0].starts_with(&format!("{name}.build_addr(")),
            "{name}: {}",
            describe(&out)
        );
    }

    let ws = Workspace::new().expect("workspace");
    load_as(&ws, &dist, "go", "my-go", GO_OPTIONS);
    let out = ws.run(&dist, &["inspect", "functions"]).expect("run");
    assert!(
        !out.status.success(),
        "loaded a plugin whose manifest name is not a namespace: {}",
        describe(&out)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let manifest = ws.root().join("heph-go-plugin.json");
    for want in [
        "invalid plugin name \"my-go\"",
        "[a-z_][a-z0-9_]*",
        &format!("plugin manifest {}", in_message(&ws, &manifest)),
    ] {
        assert!(
            stderr.contains(want),
            "missing {want:?}: {}",
            describe(&out)
        );
    }
}

/// The cdylib rows of the spec's name map (the builtin rows are pinned in the
/// root crate's `bootstrap` tests): each shipped driver answers to its new
/// `<plugin>.<local>` name, and the name it had before is an unknown driver.
#[test]
fn shipped_names_match_the_name_map() {
    let dist = Dist::locate();
    /// `(plugin, options, [(new name, old name)])`.
    type Row<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);
    let rows: [Row; 3] = [
        (
            "go",
            GO_OPTIONS,
            &[
                ("go.golist", "go_golist"),
                ("go.toolchain", "go_toolchain"),
                ("go.compile", "go_compile"),
                ("go.download", "go_download"),
                ("go.testmain", "go_testmain"),
                ("go.lint", "go_lint"),
                ("go.lint_gate", "go_lint_gate"),
                ("go.lint_fix", "go_lint_fix"),
                // Never had a flat name; listed so the shipped cdylib is held
                // to registering it.
                ("go.lint_facts", "go_lint_facts"),
                ("go.lint_std_facts", "go_lint_std_facts"),
                // Likewise (`lint-inspect`, A18).
                ("go.lint_inspect", "go_lint_inspect"),
                ("go.format", "go_format"),
                ("go.format_check", "go_format_check"),
            ],
        ),
        (
            "oci",
            "",
            &[
                ("oci.docker_build", "docker_build"),
                ("oci.image", "oci_image"),
                ("oci.layer", "oci_layer"),
                ("oci.index", "oci_index"),
                ("oci.pull", "oci_pull"),
                ("oci.push", "oci_push"),
                ("oci.load", "oci_load"),
                ("oci.builder_platform", "oci_builder_platform"),
                ("oci.runner", "oci_runner"),
                // Never had a flat name; listed so the shipped cdylib is held
                // to registering them.
                ("oci.exists", "oci_exists"),
                ("oci.tag", "oci_tag"),
            ],
        ),
        ("devenv", "", &[("devenv.runner", "devenv_runner")]),
    ];
    for (plugin, options, names) in rows {
        let ws = Workspace::new().expect("workspace");
        load_as(&ws, &dist, plugin, plugin, options);
        // One target per name; `inspect def` reaches each driver's `parse`
        // without running anything. A config error is fine — it came from the
        // driver — but "driver not found" means the name is not registered.
        let mut build = String::new();
        for (i, (new, old)) in names.iter().enumerate() {
            build.push_str(&format!("target(name = \"new{i}\", driver = \"{new}\")\n"));
            build.push_str(&format!("target(name = \"old{i}\", driver = \"{old}\")\n"));
        }
        ws.write("pkg/BUILD", &build).expect("write BUILD");
        for (i, (new, old)) in names.iter().enumerate() {
            let out = ws
                .run(&dist, &["inspect", "def", &format!("//pkg:new{i}")])
                .expect("run");
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                !combined.contains(&format!("driver not found: {new}")),
                "{new} is not registered: {}",
                describe(&out)
            );
            let out = ws
                .run(&dist, &["inspect", "def", &format!("//pkg:old{i}")])
                .expect("run");
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                combined.contains(&format!("driver not found: {old}")),
                "the old name {old} must not resolve: {}",
                describe(&out)
            );
        }
    }
}

/// The C body of a skewed plugin's create and log-sink entries: each exports
/// its stabby probe, and the probe answers "not my layout" — what a plugin
/// built against another `PluginComponents` layout looks like to the host.
const SKEWED_ENTRIES: &str = "void *heph_plugin_create_stabbied_v3(const void *r) { (void)r; return 0; }\n\
     void heph_plugin_create(void) {}\n\
     void *heph_plugin_set_log_sink_stabbied_v3(const void *r) { (void)r; return 0; }\n\
     void heph_plugin_set_log_sink(void) {}\n";

/// The C source of a fixture reporting ABI `version` (none when `None`).
fn fixture_source(version: Option<&str>) -> String {
    match version {
        Some(v) => {
            format!(
                "{SKEWED_ENTRIES}const char *heph_plugin_abi_semver(void) {{ return \"{v}\"; }}\n"
            )
        }
        None => SKEWED_ENTRIES.to_string(),
    }
}

/// Build `source` with the system C compiler as plugin `drift`, load it, and
/// return the dylib's path and the run's stderr. The load must fail (exit 1).
///
/// The system C compiler, because a checked-in binary per platform, or a whole
/// fixture crate staged with the release artifacts, would cost more than the
/// seam it covers.
fn load_refused_fixture(dist: &Dist, source: &str) -> (Workspace, std::path::PathBuf, String) {
    let ws = Workspace::new().expect("workspace");
    let src = ws.root().join("drift.c");
    std::fs::write(&src, source).expect("write fixture source");
    let dylib = ws
        .root()
        .join(format!("heph-drift-plugin.{}", common::DYLIB_EXT));
    let cc = std::process::Command::new(std::env::var("CC").unwrap_or_else(|_| "cc".into()))
        .args(["-shared", "-fPIC", "-o"])
        .arg(&dylib)
        .arg(&src)
        .output()
        .expect("run the C compiler (the fixture needs one: set CC)");
    assert!(cc.status.success(), "build fixture: {}", describe(&cc));

    let manifest = ws.root().join("heph-drift-plugin.json");
    // Declared, not probed: the probe refuses a skewed library as the load
    // does. The manifest requires this heph's ABI, so the refusal under test
    // is the library's own report at `dlopen`, not the manifest's.
    let host = common::host_abi().expect("this heph's plugin ABI");
    common::write_manifest_declaring(&manifest, "drift", &dylib, None, &host, &["drivers"])
        .expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");

    let mut cmd = ws.cmd(dist, &["inspect", "functions"]);
    cmd.env("HEPH_LOG", "warn");
    let out = cmd.output().expect("run");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    (ws, dylib, stderr)
}

/// The host's ABI version, as its refusal names it (`; host X.Y.Z`). This crate
/// links no workspace crate, so the version is learned from the binary.
fn host_abi(stderr: &str) -> String {
    assert!(stderr.contains("; host "), "no host version in: {stderr}");
    let (_, rest) = stderr.split_once("; host ").expect("checked above");
    let version: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    assert!(
        version.split('.').count() == 3,
        "host version {version:?} in: {stderr}"
    );
    version
}

fn assert_contains_all(stderr: &str, wants: &[&str]) {
    for want in wants {
        assert!(stderr.contains(want), "missing {want:?}: {stderr}");
    }
}

/// `path` as heph's own messages print it: relative to the workspace when
/// under it (the error-reporting spec's path rule), as a refusal naming a
/// fixture in the workspace does. A log line keeps it absolute.
fn in_message(ws: &Workspace, path: &std::path::Path) -> String {
    path.strip_prefix(ws.root())
        .expect("a fixture under the workspace")
        .display()
        .to_string()
}

/// **A plugin that reports no ABI version is refused at load, before anything
/// in it is called.** Every plugin since 0.17.0 exports
/// `heph_plugin_abi_semver`; one without it predates the check, and the skew it
/// carries may be one stabby cannot see (0.17.0's was wire-only). Its log-sink
/// entry is never probed: no warning about it means the version check ran
/// first.
#[test]
fn a_plugin_without_an_abi_version_is_refused() {
    let dist = Dist::locate();
    let (ws, dylib, stderr) = load_refused_fixture(&dist, &fixture_source(None));
    assert_contains_all(
        &stderr,
        &[
            "was built against a different heph ABI (it reports no ABI version, so it \
             predates 0.17.0; host ",
            "rebuild it against this heph",
            &format!("plugin {} was built against", in_message(&ws, &dylib)),
        ],
    );
    assert!(
        !stderr.contains("heph_plugin_set_log_sink"),
        "the refused plugin's entries must not be probed: {stderr}"
    );
}

/// **A plugin reporting an ABI outside the host's range is refused at load**,
/// naming both versions — older and newer alike.
#[test]
fn a_plugin_reporting_another_abi_is_refused() {
    let dist = Dist::locate();
    let (ws, dylib, stderr) = load_refused_fixture(&dist, &fixture_source(Some("0.1.0")));
    assert_contains_all(
        &stderr,
        &[
            "was built against a different heph ABI (plugin 0.1.0; host ",
            "rebuild it against this heph",
            &format!("plugin {} was built against", in_message(&ws, &dylib)),
        ],
    );
    let (_ws, _, stderr) = load_refused_fixture(&dist, &fixture_source(Some("999.0.0")));
    assert_contains_all(
        &stderr,
        &["(plugin 999.0.0, newer than this heph, which is unsupported; host "],
    );
    let (_ws, _, stderr) = load_refused_fixture(&dist, &fixture_source(Some("0.17")));
    assert_contains_all(
        &stderr,
        &["reports ABI version \"0.17\", which is not a version"],
    );
}

/// **A plugin whose version is accepted but whose layout is not is refused,
/// saying so.** The version check passes (the fixture reports the host's own
/// ABI, then a newer patch of it); stabby's structural check on
/// `heph_plugin_create` then refuses it.
/// The log-sink entry with a mismatched report is warned about rather than
/// skipped in silence.
#[test]
fn a_plugin_from_another_abi_is_refused() {
    let dist = Dist::locate();
    let (_ws, _, probe) = load_refused_fixture(&dist, &fixture_source(Some("0.1.0")));
    let host = host_abi(&probe);

    let (_ws, dylib, stderr) = load_refused_fixture(&dist, &fixture_source(Some(&host)));
    assert_contains_all(
        &stderr,
        &[
            &format!("was built against a different heph ABI (host {host})"),
            "reinstall plugins from the same release",
            &dylib.display().to_string(),
            // The optional entry with a mismatched type is warned about.
            "heph_plugin_set_log_sink",
        ],
    );

    // A newer *patch* is additive: the version check lets it through (so it
    // reaches the same layout refusal), never "newer than this heph".
    let mut parts = host.split('.');
    let (major, minor) = (parts.next().expect("major"), parts.next().expect("minor"));
    let patch = format!("{major}.{minor}.99");
    let (_ws, _, stderr) = load_refused_fixture(&dist, &fixture_source(Some(&patch)));
    assert_contains_all(
        &stderr,
        &[&format!(
            "was built against a different heph ABI (host {host})"
        )],
    );
    assert!(
        !stderr.contains("newer than this heph"),
        "a newer patch is in the lane: {stderr}"
    );
}

/// **The release binary hands a real cdylib driver its allotment.**
///
/// The allotment rides `ManagedRunRequest.allotment` (field 15, since 0.17.4)
/// from the host's run request, through the stabby seam, into the cdylib's own
/// managed layer. `convert_stabby.rs`'s round-trip proves the encoding; only a real
/// `dlopen` proves the host fills the field and the plugin's copy of the SDK
/// reads it. The test cdylib's `allot` driver writes what it was told into its
/// output (each granted pool as `<pool>=<amount>`, or `told-nothing`).
///
/// Two rows under `-j 2`: `cpu: 2` with `memory: "1G"` is told both; `cpu: 16`
/// is clamped to the capacity and told 2, and no memory since it reserved
/// none.
#[test]
fn allotment_crosses_the_plugin_seam() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.test_plugin("entrypoint");
    assert!(dylib.is_file(), "missing {}", dylib.display());
    let manifest = ws.root().join("test-entrypoint-plugin.json");
    let sum = sha256_file(&dylib).expect("hash test cdylib");
    write_manifest(&manifest, "entrypoint_test", &dylib, Some(&sum)).expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");
    ws.write(
        "app/BUILD",
        concat!(
            "target(name = \"wide\", driver = \"entrypoint_test.allot\", ",
            "resources = {\"cpu\": 2, \"memory\": \"1G\"})\n",
            "target(name = \"clamped\", driver = \"entrypoint_test.allot\", ",
            "resources = {\"cpu\": 16})\n",
        ),
    )
    .expect("write BUILD");

    for (addr, want) in [
        ("//app:wide", "cpu=2 memory=1073741824"),
        ("//app:clamped", "cpu=2"),
    ] {
        let out = ws
            .run(&dist, &["-j", "2", "run", addr, "--cat-out"])
            .expect("run");
        assert!(out.status.success(), "{addr}: {}", describe(&out));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.trim(),
            want,
            "{addr}: the cdylib driver was not handed the run's allotment: {}",
            describe(&out)
        );
    }
}

/// **`native_plugin_from_store`: a real cdylib from a `core.native` manifest
/// loads from the plugin store**, from a plain and from a `zstd` asset: each
/// is a relative url beside a `path:` manifest, so heph verifies its checksum,
/// decodes it and stores it, and `dlopen`s the stored copy. Only a real
/// `dlopen` of the stored bytes proves the store hands the loader a usable
/// library (its mode, its name, the decoded bytes).
///
/// And a manifest whose `entries` list fewer kinds than the library returns
/// is refused (I14): the host returns exactly the kinds its entries run.
#[test]
fn native_plugin_from_store() {
    let dist = Dist::locate();
    let lib = dist.test_plugin("entrypoint");
    assert!(lib.is_file(), "missing {}", lib.display());
    let probe = common::probe_native(&lib, None).expect("probe the test cdylib");
    let kinds: Vec<&str> = probe.kinds.iter().map(String::as_str).collect();
    let bytes = std::fs::read(&lib).expect("read the test cdylib");

    let zst_name = format!("test-entrypoint-plugin.{}.zst", common::DYLIB_EXT);
    let zst = zstd::encode_all(bytes.as_slice(), 3).expect("zstd-compress the test cdylib");
    let zst_sum = {
        use sha2::{Digest as _, Sha256};
        format!("sha256:{}", hex::encode(Sha256::digest(&zst)))
    };
    let (os, arch) = common::host_os_arch();

    for encoded in [false, true] {
        let ws = Workspace::new().expect("workspace");
        let manifest = ws.root().join("test-entrypoint-plugin.json");
        if encoded {
            std::fs::write(ws.root().join(&zst_name), &zst).expect("write the .zst");
            common::write_manifest_json(
                &manifest,
                &serde_json::json!({
                    "manifest": 1,
                    "name": "entrypoint_test",
                    "version": "e2e",
                    "host": {"name": "core.native", "requires": probe.abi},
                    "entries": kinds.iter().map(|k| ((*k).to_owned(), "lib".into()))
                        .collect::<serde_json::Map<_, _>>(),
                    "assets": {"lib": [{
                        "os": os, "arch": arch, "url": zst_name,
                        "encoding": "zstd", "checksum": zst_sum,
                    }]},
                }),
            )
            .expect("write manifest");
        } else {
            let sum = sha256_file(&lib).expect("hash test cdylib");
            common::write_manifest_declaring(
                &manifest,
                "entrypoint_test",
                &lib,
                Some(&sum),
                &probe.abi,
                &kinds,
            )
            .expect("write manifest");
        }
        ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
            .expect("write config");

        let out = ws.run(&dist, &["tool", "plugin", "list"]).expect("run");
        assert!(
            out.status.success(),
            "encoded={encoded}: {}",
            describe(&out)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("plugin \"entrypoint_test\" e2e (manifest "),
            "encoded={encoded}: the plugin is not listed: {}",
            describe(&out)
        );

        // The library it loaded is the store's copy of the decoded bytes.
        let store = ws.home().join(".heph/plugins/store");
        assert!(
            holds_file_with(&store, &bytes),
            "encoded={encoded}: no file under {} holds the library's bytes",
            store.display()
        );
    }

    // `entries` lists one kind fewer than the library returns: the gh
    // library, which returns several (the test cdylib returns only drivers).
    let lib = dist.plugin("gh");
    assert!(lib.is_file(), "missing {}", lib.display());
    let probe = common::probe_native(&lib, None).expect("probe the gh cdylib");
    let kinds: Vec<&str> = probe.kinds.iter().map(String::as_str).collect();
    let Some((dropped, listed)) = kinds.split_last().filter(|(_, rest)| !rest.is_empty()) else {
        panic!("the gh cdylib must return at least two kinds: {kinds:?}");
    };
    let ws = Workspace::new().expect("workspace");
    let manifest = ws.root().join("heph-gh-plugin.json");
    let sum = sha256_file(&lib).expect("hash gh cdylib");
    common::write_manifest_declaring(&manifest, "gh", &lib, Some(&sum), &probe.abi, listed)
        .expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");
    let out = ws.run(&dist, &["tool", "plugin", "list"]).expect("run");
    assert!(
        !out.status.success(),
        "loaded a plugin returning {dropped}, which its entries do not list: {}",
        describe(&out)
    );
    assert_contains_all(
        &String::from_utf8_lossy(&out.stderr),
        &[
            "plugin \"gh\" (host core.native, manifest ",
            &format!("returned {dropped}, which none of its entries on core.native lists"),
        ],
    );
}

/// Whether any regular file under `dir` has exactly `want` as its contents.
fn holds_file_with(dir: &std::path::Path, want: &[u8]) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        let path = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => holds_file_with(&path, want),
            Ok(t) if t.is_file() => {
                e.metadata().is_ok_and(|m| m.len() == want.len() as u64)
                    && std::fs::read(&path).is_ok_and(|b| b == want)
            }
            _ => false,
        }
    })
}

/// A workspace loading the test cdylib as `entrypoint_test`, with `app/BUILD`
/// set to `build`.
fn entrypoint_workspace(dist: &Dist, build: &str) -> Workspace {
    let dylib = dist.test_plugin("entrypoint");
    assert!(dylib.is_file(), "missing {}", dylib.display());
    let ws = Workspace::new().expect("workspace");
    let manifest = ws.root().join("test-entrypoint-plugin.json");
    let sum = sha256_file(&dylib).expect("hash test cdylib");
    write_manifest(&manifest, "entrypoint_test", &dylib, Some(&sum)).expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");
    ws.write("app/BUILD", build).expect("write BUILD");
    ws
}

/// `heph run //app:t` in `ws`, with `env` set.
fn run_app(ws: &Workspace, dist: &Dist, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = ws.cmd(dist, args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn heph");
    wait_output(child, RUN_DEADLINE).expect("heph run")
}

/// **A cdylib driver's host paths reach the manifest across a real `dlopen`.**
///
/// The test cdylib's `hostpaths` driver declares the path its target names
/// and writes `run=<nanoseconds>`, so equal bytes are a hit and new bytes a
/// re-run: a second run hits, and with the path deleted the entry is stale
/// and re-runs. (A plugin from before host paths can no longer load: see
/// [`an_old_cdylib_is_refused_by_the_minimum`].)
#[test]
fn cdylib_host_paths_reach_the_manifest() {
    let dist = Dist::locate();
    let ws = entrypoint_workspace(&dist, "");
    let store = ws.root().join("store");
    std::fs::create_dir_all(&store).expect("mkdir store");
    let path = store.join("env");
    std::fs::write(&path, b"").expect("create host path");
    ws.write(
        "app/BUILD",
        &format!(
            "target(name = \"t\", driver = \"entrypoint_test.hostpaths\", path = {:?})\n",
            path.display().to_string()
        ),
    )
    .expect("write BUILD");

    let run = || -> String {
        let out = run_app(&ws, &dist, &["run", "//app:t", "--cat-out"], &[]);
        assert!(out.status.success(), "{}", describe(&out));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let first = run();
    assert!(first.starts_with("run="), "{first}");
    assert_eq!(run(), first, "the second run hits");

    std::fs::remove_file(&path).expect("delete host path");
    assert_ne!(
        run(),
        first,
        "the declared path is gone: the entry is stale"
    );
}

/// **P14 / U40: a real cdylib from the 0.21 lane is refused at load, exit 1.**
/// With `HEPH_TEST_PLUGIN_ABI_0_21` the test cdylib reports 0.21.3, the last
/// ABI before create errors: a create that failed there left `meta` empty,
/// which this host would read as success, so the minimum (0.22 then, 0.23
/// since `${runtime_read://}`, 0.24 since attached targets, 0.25 since
/// credential presenters, 0.26 since cache backends, 0.27 since `origin_id` is
/// keyed, 0.28 since `ctx.asset`) refuses it, naming both versions, before
/// calling anything in it.
#[test]
fn an_old_cdylib_is_refused_by_the_minimum() {
    let dist = Dist::locate();
    let ws = entrypoint_workspace(
        &dist,
        "target(name = \"t\", driver = \"entrypoint_test.fault\")\n",
    );
    let out = run_app(
        &ws,
        &dist,
        &["run", "//app:t"],
        &[("HEPH_TEST_PLUGIN_ABI_0_21", "1")],
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_contains_all(
        &String::from_utf8_lossy(&out.stderr),
        &[
            "was built against a different heph ABI (plugin 0.21.3; host ",
            ", which loads ^0.28.0)",
        ],
    );
}

/// **D24: a plugin from the 0.27 lane is refused at load**, naming both
/// versions. 0.28.0 is the floor since `ctx.asset` joined the registry
/// handle's vtable, a layout a 0.27 plugin does not have: loaded, it would
/// call the host's registry with the wrong layout.
#[test]
fn a_plugin_below_the_abi_floor_is_refused() {
    let dist = Dist::locate();
    let (ws, dylib, stderr) = load_refused_fixture(&dist, &fixture_source(Some("0.27.1")));
    assert_contains_all(
        &stderr,
        &[
            "was built against a different heph ABI (plugin 0.27.1; host ",
            ", which loads ^0.28.0)",
            "rebuild it against this heph",
            &format!("plugin {} was built against", in_message(&ws, &dylib)),
        ],
    );
}

/// **O2, D20: a third-party presenter crosses a real `dlopen` and is held to
/// its declaration.** The test cdylib's `vault` presenter loads, and the
/// plugin with it. Made to also declare `PATH`, which the host reserves, the
/// load is refused at registration, naming the presenter by its component and
/// the name, before any presentation could use it.
#[test]
fn a_third_party_presenter_is_loaded_and_held_to_its_declaration() {
    let dist = Dist::locate();
    let ws = entrypoint_workspace(&dist, "");

    let loaded = run_app(&ws, &dist, &["inspect", "functions"], &[]);
    assert_eq!(loaded.status.code(), Some(0), "{}", describe(&loaded));

    let refused = run_app(
        &ws,
        &dist,
        &["inspect", "functions"],
        &[("HEPH_TEST_PLUGIN_VAULT", "reserved")],
    );
    assert_eq!(refused.status.code(), Some(1), "{}", describe(&refused));
    assert_contains_all(
        &String::from_utf8_lossy(&refused.stderr),
        &["presenter `entrypoint_test.vault` sets `PATH`, which the host reserves"],
    );
}

/// **D14: a cdylib's log lines are scrubbed of the material this process
/// holds.** The material is acquired after the plugin loaded (a credential
/// of the run), and the test cdylib's `fault` driver logs it on the second
/// line of a two-line event, as a careless plugin would. The host's scrub of
/// the forwarded event replaces it; the first line, which holds no material,
/// is kept, so the event did reach stderr.
#[test]
fn plugin_log_lines_are_scrubbed_with_the_live_redaction_set() {
    let dist = Dist::locate();
    let ws = entrypoint_workspace(
        &dist,
        "target(name = \"t\", driver = \"entrypoint_test.fault\", credentials = [\"//auth:c\"])\n",
    );
    // A `printf` format and its arguments: the BUILD file never holds the
    // material in one piece.
    ws.write(
        "auth/BUILD",
        r#"
target(
    name    = "c",
    driver  = "auth.credential",
    sources = [heph.auth.exec(
        ["sh", "-c", "printf '{\"token\":\"%s-%s\"}' d14-plugin material"],
        fields = {"token": "token"},
    )],
    present = {"env": {"TOKEN": "${token}"}},
)
"#,
    )
    .expect("write auth/BUILD");

    let out = run_app(&ws, &dist, &["run", "//app:t"], &[("HEPH_LOG", "warn")]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_contains_all(
        &stderr,
        &["fault: logging a credential", "TOKEN=[redacted] (careless)"],
    );
    assert!(
        !stderr.contains("d14-plugin-material"),
        "the material reached stderr: {stderr}"
    );
}

/// What the test cdylib's `templates/greeting.txt` holds.
const GREETING: &str = "hello from a template\n";

/// The `protoc` asset: a tool that announces itself.
const PROTOC: &str = "#!/bin/sh\necho protoc-ran\n";

/// A ustar archive of one regular file `name` (mode 0644) holding `data`:
/// what a release would ship, written by hand since this crate links no tar
/// writer and a host `tar` may add entries of its own (macOS's AppleDouble
/// files).
fn tar_one(name: &str, data: &[u8]) -> Vec<u8> {
    fn put(h: &mut [u8], at: usize, field: &[u8]) {
        if let Some(dst) = h.get_mut(at..at + field.len()) {
            dst.copy_from_slice(field);
        }
    }
    let mut h = [0u8; 512];
    put(&mut h, 0, name.as_bytes());
    put(&mut h, 100, b"0000644\0");
    put(&mut h, 108, b"0000000\0");
    put(&mut h, 116, b"0000000\0");
    put(&mut h, 124, format!("{:011o}\0", data.len()).as_bytes());
    put(&mut h, 136, b"00000000000\0");
    put(&mut h, 148, b"        ");
    put(&mut h, 156, b"0");
    put(&mut h, 257, b"ustar\0");
    put(&mut h, 263, b"00");
    let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
    put(&mut h, 148, format!("{sum:06o}\0 ").as_bytes());
    let mut out = h.to_vec();
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(512) * 512 + 1024, 0);
    out
}

/// A workspace loading the test cdylib as `entrypoint_test` with two more
/// assets beside its library, both lazy (fetched into the store on first
/// use): `templates`, a tar holding `greeting.txt`, and `protoc`, an
/// executable file. `app/BUILD` runs the `assets` driver.
fn assets_workspace(dist: &Dist) -> Workspace {
    let lib = dist.test_plugin("entrypoint");
    assert!(lib.is_file(), "missing {}", lib.display());
    let probe = common::probe_native(&lib, None).expect("probe the test cdylib");
    let ws = Workspace::new().expect("workspace");
    let manifest = ws.root().join("test-entrypoint-plugin.json");
    let file = common::place_beside(&manifest, &lib).expect("place the library");
    std::fs::write(
        ws.root().join("templates.tar"),
        tar_one("greeting.txt", GREETING.as_bytes()),
    )
    .expect("write the templates");
    ws.write("protoc", PROTOC).expect("write protoc");
    let (os, arch) = common::host_os_arch();
    common::write_manifest_json(
        &manifest,
        &serde_json::json!({
            "manifest": 1,
            "name": "entrypoint_test",
            "version": "e2e",
            "host": {"name": "core.native", "requires": probe.abi},
            // Every kind the library returns (I14), as the probe reports them.
            "entries": probe.kinds.iter()
                .map(|k| (k.clone(), serde_json::Value::from("lib")))
                .collect::<serde_json::Map<_, _>>(),
            "assets": {
                "lib": [{"os": os, "arch": arch, "url": file,
                         "checksum": sha256_file(&lib).expect("hash test cdylib")}],
                "templates": [{"url": "templates.tar", "encoding": "tar",
                               "checksum": sha256_file(&ws.root().join("templates.tar"))
                                   .expect("hash templates")}],
                "protoc": [{"url": "protoc", "executable": true,
                            "checksum": sha256_file(&ws.root().join("protoc"))
                                .expect("hash protoc")}],
            },
        }),
    )
    .expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");
    ws.write(
        "app/BUILD",
        "target(name = \"t\", driver = \"entrypoint_test.assets\")\n",
    )
    .expect("write BUILD");
    ws
}

/// **A real cdylib reads its own files through `ctx.asset` (ABI 0.28.0).**
///
/// The test cdylib's `assets` driver asks the host for `templates` and
/// `protoc` across the ABI, reads `greeting.txt` through the verified
/// `PluginTree`, and runs `protoc` from its asset through `execrunner`. Its
/// def hash folds the files' digests, never a path: two workspaces at other
/// paths, with other homes (so other stores), give one `hashin`. A cdylib
/// reporting 0.27.1, from before `ctx.asset`, is refused by the ABI check.
#[test]
fn native_plugin_reads_an_asset() {
    let dist = Dist::locate();
    let hashins: Vec<String> = (0..2)
        .map(|_| {
            let ws = assets_workspace(&dist);
            let out = run_app(&ws, &dist, &["run", "//app:t", "--cat-out"], &[]);
            assert!(out.status.success(), "{}", describe(&out));
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                format!("template={GREETING}protoc=protoc-ran\n"),
                "{}",
                describe(&out)
            );
            let out = run_app(&ws, &dist, &["inspect", "hashin", "//app:t"], &[]);
            assert!(out.status.success(), "{}", describe(&out));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        })
        .collect();
    assert!(!hashins[0].is_empty());
    assert_eq!(
        hashins[0], hashins[1],
        "a path reached the def hash: the key moved with the workspace"
    );

    let ws = assets_workspace(&dist);
    let out = run_app(
        &ws,
        &dist,
        &["run", "//app:t"],
        &[("HEPH_TEST_PLUGIN_ABI_0_27", "1")],
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_contains_all(
        &String::from_utf8_lossy(&out.stderr),
        &[
            "was built against a different heph ABI (plugin 0.27.1; host ",
            ", which loads ^0.28.0)",
        ],
    );
}

/// **`mixed_native_and_starlark`: one manifest, a real cdylib's drivers and
/// Starlark functions.** The `core.native` host runs the `drivers` entry
/// from the test cdylib (`dlopen`ed in place), and the `buildfile.starlark`
/// host runs the `functions` entry; both assets are `local`. A BUILD file calls `heph.entrypoint_test.app(...)`, which declares
/// a target on the cdylib's `allot` driver, and it runs there. Only a real
/// `dlopen` proves the two hosts of one manifest meet: the Starlark
/// function names a driver that exists only once the library is loaded.
#[test]
fn mixed_native_and_starlark() {
    let dist = Dist::locate();
    let lib = dist.test_plugin("entrypoint");
    assert!(lib.is_file(), "missing {}", lib.display());
    let probe = common::probe_native(&lib, None).expect("probe the test cdylib");
    let ws = Workspace::new().expect("workspace");
    let manifest = ws.root().join("test-entrypoint-plugin.json");
    let file = common::place_beside(&manifest, &lib).expect("place the library");
    ws.write(
        "src/functions.star",
        "def app(name):\n    target(name = name, driver = \"entrypoint_test.allot\")\n",
    )
    .expect("write functions");
    let (os, arch) = common::host_os_arch();
    // Every kind the library returns on core.native (I14), as the probe
    // reports them; `functions` run on the Starlark host.
    let mut entries: serde_json::Map<_, _> = probe
        .kinds
        .iter()
        .map(|k| (k.clone(), serde_json::Value::from("lib")))
        .collect();
    assert!(
        !entries.contains_key("functions"),
        "the test cdylib returns functions; they would shadow the Starlark entry"
    );
    entries.insert(
        "functions".to_owned(),
        serde_json::json!({"host": {"name": "buildfile.starlark", "requires": 1},
                           "path": "src/functions.star"}),
    );
    common::write_manifest_json(
        &manifest,
        &serde_json::json!({
            "manifest": 1,
            "name": "entrypoint_test",
            "version": "e2e",
            "host": {"name": "core.native", "requires": probe.abi},
            "entries": entries,
            "assets": {
                // A manifest's assets are all `local` or all `url`.
                "lib": [{"os": os, "arch": arch, "local": file}],
                "src": [{"local": "src"}],
            },
        }),
    )
    .expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");
    ws.write("app/BUILD", "heph.entrypoint_test.app(name = \"t\")\n")
        .expect("write BUILD");

    let out = run_app(&ws, &dist, &["run", "//app:t", "--cat-out"], &[]);
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "cpu=1",
        "the Starlark function's target did not run on the cdylib's driver: {}",
        describe(&out)
    );
}

/// How many lazy assets [`many_lazy_assets_held`]'s target depends on: more
/// than the soft limit it starts heph under.
const MANY: usize = 300;

/// **A target holds hundreds of lazy assets under a low open-file limit.**
///
/// heph, started with a soft `RLIMIT_NOFILE` of 256 (macOS's default), runs
/// a target depending on 300 distinct lazy assets of the test cdylib: every
/// asset is fetched and held while the target is staged, and none fails
/// with "Too many open files".
#[test]
fn many_lazy_assets_held() {
    use std::os::unix::process::CommandExt as _;
    let dist = Dist::locate();
    let lib = dist.test_plugin("entrypoint");
    assert!(lib.is_file(), "missing {}", lib.display());
    let probe = common::probe_native(&lib, None).expect("probe the test cdylib");
    let ws = Workspace::new().expect("workspace");
    let manifest = ws.root().join("test-entrypoint-plugin.json");
    let file = common::place_beside(&manifest, &lib).expect("place the library");
    let (os, arch) = common::host_os_arch();
    let mut assets = serde_json::Map::new();
    assets.insert(
        "lib".to_owned(),
        serde_json::json!([{"os": os, "arch": arch, "url": file,
                            "checksum": sha256_file(&lib).expect("hash test cdylib")}]),
    );
    let mut deps = Vec::with_capacity(MANY);
    for i in 0..MANY {
        let name = format!("a{i:03}");
        ws.write(format!("lazy/{name}"), &format!("asset {i}\n"))
            .expect("write asset");
        let sum = sha256_file(&ws.root().join("lazy").join(&name)).expect("hash asset");
        assets.insert(
            name.clone(),
            serde_json::json!([{"url": format!("lazy/{name}"), "checksum": sum}]),
        );
        deps.push(format!(
            "\"//@heph/plugin/entrypoint_test:file@path=\\\"{name}\\\"\""
        ));
    }
    common::write_manifest_json(
        &manifest,
        &serde_json::json!({
            "manifest": 1,
            "name": "entrypoint_test",
            "version": "e2e",
            "host": {"name": "core.native", "requires": probe.abi},
            // Every kind the library returns (I14), as the probe reports them.
            "entries": probe.kinds.iter()
                .map(|k| (k.clone(), serde_json::Value::from("lib")))
                .collect::<serde_json::Map<_, _>>(),
            "assets": assets,
        }),
    )
    .expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");
    ws.write(
        "app/BUILD",
        &format!(
            "target(name = \"t\", driver = \"bash\", run = \"cat $SRC | wc -l > $OUT\", \
             out = \"n.txt\", deps = [{}])\n",
            deps.join(", ")
        ),
    )
    .expect("write BUILD");

    let mut cmd = ws.cmd(&dist, &["run", "//app:t", "--cat-out"]);
    let low_soft_limit = || {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit/setrlimit on this process, with a valid pointer.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut lim) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        lim.rlim_cur = 256;
        // SAFETY: as above.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const lim) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    };
    // SAFETY: the closure only calls getrlimit(2)/setrlimit(2), which are
    // async-signal-safe, between fork and exec.
    unsafe { cmd.pre_exec(low_soft_limit) };
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn heph");
    let out = wait_output(child, RUN_DEADLINE).expect("heph run");
    assert!(out.status.success(), "{}", describe(&out));
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("Too many open files"),
        "{}",
        describe(&out)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        MANY.to_string(),
        "{}",
        describe(&out)
    );
}

/// `heph run //app:t` on a target of the test cdylib's `fault` driver, with
/// `HEPH_TEST_PLUGIN_FAULT=<call>` making that call panic.
fn run_fault(call: &str) -> Output {
    run_fault_on(
        call,
        "target(name = \"t\", driver = \"entrypoint_test.fault\")\n",
    )
}

/// [`run_fault`] with `app/BUILD` set to `build`.
fn run_fault_on(call: &str, build: &str) -> Output {
    let dist = Dist::locate();
    let ws = entrypoint_workspace(&dist, build);
    run_app(
        &ws,
        &dist,
        &["run", "//app:t"],
        &[("HEPH_TEST_PLUGIN_FAULT", call)],
    )
}

/// A panic in plugin code at the seam is the call's error: std's panic hook
/// never writes its raw `thread '…' panicked at <file>:<line>` to stderr.
fn assert_no_raw_hook_output(out: &Output) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("panicked at"),
        "the panic hook's raw output reached stderr: {}",
        describe(out)
    );
}

/// **STAGE-14 (PR 7): a driver whose `config()` panics while the cdylib is
/// created exits 1, never 134.** The SDK catches the panic and the export of
/// that driver fails; since PR 9 that fails the create, and the load with it.
#[test]
fn cdylib_config_panic_exits_1() {
    let out = run_fault("config");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_no_raw_hook_output(&out);
    assert_contains_all(
        &String::from_utf8_lossy(&out.stderr),
        &[
            "plugin \"entrypoint_test\" failed to create",
            "fault: config exploded",
        ],
    );
}

/// **STAGE-14 (PR 9): a cdylib whose create panics exits 1, never 134**,
/// naming the plugin and the panic's payload. The SDK's `create_entry`
/// catches it and reports it in `PluginComponents.meta`; std's panic hook
/// prints nothing raw.
#[test]
fn cdylib_create_panic_exits_1() {
    let out = run_fault("create_panic");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_no_raw_hook_output(&out);
    assert_contains_all(
        &String::from_utf8_lossy(&out.stderr),
        &[
            "plugin \"entrypoint_test\" failed to create",
            "panicked during create: fault: create_panic exploded",
        ],
    );
}

/// **STAGE-15 (PR 9): a cdylib whose create returns an error fails the load,
/// exit 1, with the error**, instead of loading as a plugin with no drivers
/// and failing later on "unknown driver".
#[test]
fn cdylib_create_error_fails_load_exit_1() {
    let out = run_fault("create_error");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_contains_all(
        &stderr,
        &[
            "plugin \"entrypoint_test\" failed to create",
            "fault: create failed",
        ],
    );
    assert!(!stderr.contains("unknown driver"), "{}", describe(&out));
}

/// **STAGE-13: a panic in a cdylib driver's `run` fails the target, naming the
/// plugin, the driver as `<plugin>.<local>` and the payload**, instead of a
/// run stream that ends with no result.
#[test]
fn cdylib_run_panic_names_plugin_driver_payload() {
    let out = run_fault("run");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "plugin `entrypoint_test` panicked in driver `entrypoint_test.fault` during run(//app:t)"
        ),
        "{}",
        describe(&out)
    );
    assert!(stderr.contains("fault: run exploded"), "{}", describe(&out));
    assert_no_raw_hook_output(&out);
}

/// **STAGE-12: a panic in a cdylib driver's `parse` already failed the target;
/// now it names the driver `<plugin>.<local>` and the raw panic-hook output
/// stays off stderr.**
#[test]
fn cdylib_parse_panic_no_raw_hook_output_driver_named() {
    let out = run_fault("parse");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("panicked in driver `entrypoint_test.fault` during parse(//app:t)"),
        "{}",
        describe(&out)
    );
    assert!(
        stderr.contains("fault: parse exploded"),
        "{}",
        describe(&out)
    );
    assert_no_raw_hook_output(&out);
}

/// `heph run <addr>` in a workspace of the test cdylib, whose provider
/// (exported under `HEPH_TEST_PLUGIN_FAULT=get|probe` only) panics in
/// `call`: the call's error names the plugin, the provider and the payload,
/// exit 1, and std's panic hook prints nothing raw.
fn assert_provider_panic_is_the_calls_error(call: &str, addr: &str, during: &str) {
    let dist = Dist::locate();
    let ws = entrypoint_workspace(
        &dist,
        "target(name = \"t\", driver = \"entrypoint_test.fault\")\n",
    );
    // Under `HEPH_TEST_PLUGIN_FAULT=get|probe` the library also returns a
    // provider, and a host returns exactly the kinds its entries list (I14):
    // the manifest lists it beside what the probe (run without the fault)
    // reports, as a real plugin's would.
    let lib = dist.test_plugin("entrypoint");
    let sum = sha256_file(&lib).expect("hash test cdylib");
    let probe = common::probe_native(&lib, None).expect("probe the test cdylib");
    let mut kinds: Vec<&str> = probe.kinds.iter().map(String::as_str).collect();
    if !kinds.contains(&"providers") {
        kinds.push("providers");
    }
    common::write_manifest_declaring(
        &ws.root().join("test-entrypoint-plugin.json"),
        "entrypoint_test",
        &lib,
        Some(&sum),
        &probe.abi,
        &kinds,
    )
    .expect("write manifest");
    let out = run_app(
        &ws,
        &dist,
        &["run", addr],
        &[("HEPH_TEST_PLUGIN_FAULT", call)],
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_no_raw_hook_output(&out);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!(
            "plugin `entrypoint_test` panicked in provider `entrypoint_test` during {during}"
        )),
        "{}",
        describe(&out)
    );
    assert!(
        stderr.contains(&format!("fault: {call} exploded")),
        "{}",
        describe(&out)
    );
}

/// **Item 6: a panic in a cdylib provider's `get` is that `get`'s error**,
/// naming the plugin, exit 1. The buildfile provider, asked first, has no
/// `//app:gone`, so the engine asks the cdylib's.
#[test]
fn cdylib_provider_get_panic_is_the_gets_error() {
    assert_provider_panic_is_the_calls_error("get", "//app:gone", "get(//app:gone)");
}

/// **Item 6**, as [`cdylib_provider_get_panic_is_the_gets_error`] for
/// `probe`, which the engine calls on the target's package before its `get`.
#[test]
fn cdylib_provider_probe_panic_is_the_probes_error() {
    assert_provider_panic_is_the_calls_error("probe", "//app:t", "probe(app)");
}

/// **STAGE-12**, as [`cdylib_parse_panic_no_raw_hook_output_driver_named`] for
/// `apply_transitive`. The engine calls it only for a target with a dep whose
/// `transitive` is not empty, so `t` takes `d`, which declares one.
#[test]
fn cdylib_apply_transitive_panic_no_raw_hook_output_driver_named() {
    let out = run_fault_on(
        "apply_transitive",
        concat!(
            "target(name = \"d\", driver = \"entrypoint_test.fault\",\n",
            "       transitive = {\"env\": {\"FAULT_DEP\": \"1\"}})\n",
            "target(name = \"t\", driver = \"entrypoint_test.fault\", dep = \":d\")\n",
        ),
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "panicked in driver `entrypoint_test.fault` during apply_transitive(//app:t)"
        ),
        "{}",
        describe(&out)
    );
    assert!(
        stderr.contains("fault: apply_transitive exploded"),
        "{}",
        describe(&out)
    );
    assert_no_raw_hook_output(&out);
}
