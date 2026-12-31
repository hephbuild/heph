//! The cdylib plugin loader, against the cdylibs CI actually publishes.
//!
//! In-process tests construct `plugin-go` / `plugin-gh` directly and call them
//! as Rust code, so they never load a library. They cannot see what breaks only
//! when one is loaded:
//!
//! - a symbol missing from the built `.so`/`.dylib`;
//! - an ABI version the host refuses;
//! - a plugin whose own statically-linked tokio/tracing misbehaves inside
//!   another process;
//! - the path from the manifest to the checksum to `dlopen`.

mod common;

use std::process::{Output, Stdio};

use common::{
    BASE_CONFIG, Dist, RUN_DEADLINE, Workspace, clear_actions_env, describe, host_go, sha256_file,
    wait_output, walk_files, write_manifest,
};

/// The k8s plugin has a presenter and a function, and its library has the SDK's code for those two
/// kinds alone. The code for all eight kinds would add 6 MB. The test reads the symbols, which a
/// published library keeps. On a stripped library it fails, because it finds no kind at all.
#[test]
fn a_shipped_library_serves_only_the_kinds_it_has() {
    let bytes = std::fs::read(Dist::locate().plugin("k8s")).expect("read the k8s library");
    let has = |kind: &str| {
        let module = format!("10plugin_sdk5serve{}{kind}", kind.len());
        let module = module.as_bytes();
        bytes.windows(module.len()).any(|at| at == module)
    };
    let kinds = [
        "provider",
        "driver",
        "function",
        "hook",
        "runner",
        "presenter",
        "source",
        "backend",
    ];
    let served: Vec<_> = kinds.into_iter().filter(|kind| has(kind)).collect();
    assert_eq!(served, ["function", "presenter"]);
}

/// A shipped cdylib must load *and answer*. A `dlopen` alone proves little.
/// `inspect functions` prints the signatures that the loaded plugin sent across
/// the ABI, so this test needs a full round trip with real data.
#[test]
fn shipped_go_cdylib_loads_and_answers_across_the_abi() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("plugin-go.json");
    let sum = sha256_file(&dylib).expect("hash go cdylib");
    write_manifest(&manifest, "go", &dylib, Some(&sum)).expect("write manifest");

    // `gotool: host` keeps the fixture offline. The plugin resolves the
    // toolchain only when a Go target is built, and this test builds none, so
    // nothing is downloaded and no `go` runs.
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
/// A cdylib links its own copy of `execrunner`, with its own host registry. If
/// only the *binary*'s registry has a host, a plugin driver under a runner fails
/// with "no runner host is installed in this component". No in-process test sees
/// that failure: `plugingo-e2e` links `plugin-go` directly, and `exec_runner.rs`
/// drives the builtin bash/exec drivers. Neither does a real `dlopen`.
///
/// Go does not have to succeed, or even to exist. `gotool = "host"` resolves the
/// toolchain by spawning a bare `go` **through the runner**. When the error names
/// the `wrap` prefix, a driver in the cdylib reached the host's registry across
/// the ABI. The result of the Go build does not matter.
#[test]
fn a_cdylib_driver_runs_its_target_through_the_hosts_runner() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("plugin-go.json");
    let sum = sha256_file(&dylib).expect("hash go cdylib");
    write_manifest(&manifest, "go", &dylib, Some(&sum)).expect("write manifest");

    // A *generated* Go target names a runner only through the go plugin's
    // `runner:` option.
    ws.config(&format!(
        "{BASE_CONFIG}  - path: {}\n    options:\n      gotool: \"host\"\n      runner: \"//:runner\"\n",
        manifest.display()
    ))
    .expect("write config");

    // A `wrap` runner written by hand. `runner.json` is a plain artifact that
    // needs no plugin, so this test needs neither devenv nor docker.
    //
    // The prefix is a program that does not exist, on purpose. A `wrap` runner
    // runs the first word of its prefix, so the driver's `go env GOROOT` probe
    // tries to exec that program. `hexecrunner::output` names what a runner
    // substituted, so the failure holds the marker. It can hold it only if the
    // host sent the rewritten command back to the cdylib.
    //
    // The prefix has no shell and no quotes. Starlark strips backslash escapes
    // inside a triple-quoted string, so an `exec "$@"` prefix would silently
    // become malformed JSON.
    let runner_json = r#"{
  "version": 1,
  "fingerprint": "test:cdylib-seam",
  "runner": "wrap",
  "config": { "prefix": ["/heph-runner-reached-the-host"] }
}
"#;
    let (goos, goarch) = common::host_os_arch();
    // Both are at the workspace root. A `provider_state` applies to its own
    // package and the packages below it: the variant lookup walks *ancestors*
    // within the module. The Go package is `cmd/`, so a state in `pkg/` would
    // not reach it.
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

    // The failure this test prevents. It has its own assertion so that a
    // regression reports the cause, not only a missing marker.
    assert!(
        !combined.contains("no runner host is installed"),
        "the cdylib has no runner host; the plugin SDK installs it when the plugin starts: {combined}"
    );
    // The driver in the cdylib built a spec that names `go`, but it tried to
    // spawn the prefix of the host's wrap runner. So the rewritten command came
    // back from the host.
    assert!(
        combined.contains("/heph-runner-reached-the-host"),
        "a driver in the cdylib must spawn through the host's wrap runner: {combined}"
    );
}

/// **A cdylib driver can start a cold `session` runner.**
///
/// Plugins load on rayon workers, where there is no current tokio runtime, so
/// the loader passes the engine's runtime handle and does not look for a current
/// one. Without that handle, the host's `prepare` body runs on the plugin worker
/// that polls it. A `wrap` runner still works, because its `prepare` uses no
/// timer and no IO. A cold `session` start polls for the agent's socket with a
/// host `tokio::time::sleep`, which panics off the host runtime. The failure
/// depends on the thread that polls: on darwin/arm64 that thread can carry the
/// host runtime, and then the test passes.
///
/// Nothing in-process uses the runner first, so the session is cold when the
/// cdylib driver reaches it. The launch is a shell that creates a marker file
/// and then runs the agent, so the marker proves that the launch was spawned.
#[test]
fn a_cdylib_driver_starts_a_cold_session_runner() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("plugin-go.json");
    let sum = sha256_file(&dylib).expect("hash go cdylib");
    write_manifest(&manifest, "go", &dylib, Some(&sum)).expect("write manifest");

    ws.config(&format!(
        "{BASE_CONFIG}  - path: {}\n    options:\n      gotool: \"host\"\n      runner: \"//:runner\"\n",
        manifest.display()
    ))
    .expect("write config");

    // `sh -c SCRIPT ARG0 ARGS…`: the runner appends the agent invocation, so
    // `$0` is the heph binary and `$@` its arguments. They have no quotes,
    // because Starlark strips backslash escapes in a triple-quoted string. The
    // temp paths have no spaces.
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

    // The host needs no Go: the toolchain probe goes through the runner either
    // way, and that is the cold start under test.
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
/// `exec`s the host's Go. A hostbin or a nix wrapper has the same shape. The
/// managed drivers find `go` by name in the tool's staged file list and read the
/// launcher's GOROOT from its probe target. The prelude of `std:install` asks the
/// launcher itself. The test builds a binary and runs it, which proves that
/// `std:install`, `_golist`, compile and link all took the launcher.
///
/// The staged file list of a read-only input names the directory `bin`, not the
/// file `bin/go`. A cdylib driver that takes each line for a file finds no `go`.
/// Only this test sees that, because an in-process driver gets the artifact
/// itself: https://github.com/hephbuild/heph/pull/767
///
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

    let manifest = ws.root().join("plugin-go.json");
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
    // A toolchain with no `support_files` is a launcher. Its bytes name the
    // host Go, so they put it in the key of every Go target.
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
/// imports `//p` too. If `//b` waits inside the cdylib for what the plugin
/// computes for `//a`, the host does not see the wait, and the run hangs.
/// `crates/plugingo-e2e/tests/shared_cell_cycle.rs` has the cases. Only this
/// test runs them in a plugin that has its own statics.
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

/// (Re)write `ws`'s config to enable the shipped `gh` cdylib with `options`
/// (YAML lines already indented under the entry's `options:`, or empty).
fn configure_gh(ws: &Workspace, dist: &Dist, options: &str) {
    let dylib = dist.plugin("gh");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("plugin-gh.json");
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
/// indented, or empty) and, with `hook_enabled`, a `hook:` map that turns the
/// hook on. Without it there is no `hook:` at all, which is the default.
fn gh_options(top: &str, hook_enabled: bool) -> String {
    if hook_enabled {
        format!("{top}      hook:\n        enable: true\n")
    } else {
        top.to_string()
    }
}

/// `heph <args>` in a controlled GitHub Actions environment. The child gets no
/// `GITHUB_*`/`RUNNER_*` variable of the test's own environment: on a CI runner
/// they would point the hook at the real job's summary and token. It gets
/// `GITHUB_ACTIONS=true`, and [`step_summary`] as the step summary. This process
/// keeps its own environment. The config's `hook.enable` alone decides whether
/// the hook exists, never this environment.
fn run_gh(ws: &Workspace, dist: &Dist, args: &[&str]) -> Output {
    let mut cmd = ws.cmd(dist, args);
    clear_actions_env(&mut cmd);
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

/// The gh cdylib exports a hook, a function and drivers, and no provider. A
/// loader that handles only providers fails here and nowhere else.
///
/// `heph.gh.release_asset` is called across the ABI and its declarations come
/// back: `inspect spec` resolves the declared targets without building, so no
/// network is needed. The extract it declares is the host's builtin
/// `archive.extract`, not the cdylib's, and the release binary must have it.
/// With the gh cdylib loaded, it unpacks an archive that the `tar` of the
/// builtin coreutils made offline.
///
/// The test runs with the hook enabled (`hook: {enable: true}`) and without it.
/// Enabled, the hook writes the step summary at the end of the run. Without it,
/// nothing is written, though `GITHUB_ACTIONS` is `true`.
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
        // If a query resolves the workspace graph, the engine started with the
        // plugin registered, and with its hook when that is enabled. Subtree
        // selection needs `-e`: a bare positional argument is parsed strictly as
        // an address.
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
        // `hook.enable` alone decides whether the hook reports:
        // `GITHUB_ACTIONS=true` on its own builds no hook.
        assert_eq!(
            step_summary(&ws).is_file(),
            hook,
            "hook={hook}: {}",
            describe(&out)
        );
    }
}

/// A misused `release_asset` call fails the command with an exit code and the
/// function's message. The error crosses the ABI as a value, and heph does not end
/// on a signal.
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

/// The host decodes the gh cdylib's credential declaration when it loads the
/// library. The declaration registers the identity-token provider `gh.actions`
/// and the CI detector `gh.actions`: the plugin declares the local name, and the
/// host adds the plugin's name. In-process tests hand the declaration to the host
/// directly, so it crosses the ABI only here.
///
/// `heph auth explain --json` walks a chain that names both, and acquires
/// nothing. `heph.auth.oidc("gh.actions")` evaluates to gh's Actions token
/// request, which is skipped because no token endpoint is set. The
/// `ci:gh.actions` source below it applies in a job and is skipped outside one,
/// by the detector's own rule. A provider that gh does not declare is refused at
/// evaluation, and the error names `gh.actions` among the providers there are.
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

    // The walk under `GITHUB_ACTIONS=<actions>`. It never has an Actions token
    // endpoint, even if the runner of this test sets one.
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
/// `gh.asset_url` target that reads it, and the asset fetch, all across the ABI.
/// `inspect spec` resolves them, so the test uses neither the token nor the
/// network.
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
/// runtime. The source reads the key's variable through the host. When the
/// variable holds no key, the source refuses it, and the error that comes back
/// across the ABI does not contain the value. No request is made. When the
/// variable is unset, the source is skipped by name.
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

/// A bad plugin option does not fail the gh plugin's load. An error from its
/// create would fail the load (exit 1, see
/// [`cdylib_create_error_fails_load_exit_1`]), so the create returns a stand-in
/// hook. The plugin loads and the build resolves. When a build sends the
/// stand-in an event, it logs the option as an unknown key.
///
/// The bad options are a `serverUrl`, with the hook on and off, and a hook
/// option at the top level. The server is `release_asset`'s `server_url`
/// argument, not an option. `release_asset` reads no option, so it still declares
/// its targets. A bad `server_url` argument fails that call, and the error names
/// the argument.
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

        // The stand-in hook logs the bad key on the first event of a build. A
        // query sends hooks no event.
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

/// The go provider's `list` calls back into the engine from a worker of the
/// plugin's runtime: `states_under` returns every variant of the module. The host
/// binary builds the callback's future, and the plugin's own workers poll it. The
/// host must spawn the callback's body onto the engine runtime. Otherwise the body
/// panics ("no reactor running"). In-process tests cannot cover this: host and
/// plugin share one tokio there, so the body always finds a runtime.
///
/// The fixture is the one of plugingo-e2e's `variant_sibling`. Only `//cmd`
/// declares the `release` variant, and `//cmd` is not an ancestor of `//lib`. So
/// `//lib:build_lib@v=release` is listed only if the variants of the module came
/// back through the `states_under` callback. `gotool: host` and a query alone
/// keep the fixture offline, because a listing runs no toolchain.
#[test]
fn shipped_go_cdylib_list_calls_back_states_under_across_the_seam() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("plugin-go.json");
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

    // `--candidates` prints the listing alone, which is what crosses the ABI.
    // Without it, the query confirms each match, which runs `go list`.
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

/// `states_at` across a real cdylib: a std target is built with the variant that
/// its `vp` package declares. The plugin reads that package's BUILD file alone, so
/// a broken BUILD file below it does not fail the target. If the call did not
/// cross as `states_at`, the plugin would ask for the whole subtree, and this test
/// would fail with the error of the broken file.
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

    // The variant did come from `big`: a variant that `big` does not declare is
    // refused with an error that says so.
    let out = spec("//@heph/go/std/errors:build_lib@v=nope,vp=big");
    assert!(!out.status.success(), "{}", describe(&out));
    assert!(
        describe(&out).contains("`nope` is not declared at package `big`"),
        "{}",
        describe(&out)
    );
}

/// Listed facts cross the ABI of a real cdylib. The go plugin's `list` gives the
/// driver of each entry, and the host decides `driver(...)` from it without one
/// `get`. A `get` of any go target runs `_golist`, which needs `go`. The only
/// `go` on `PATH` here is a stub that fails, so a run that resolves even one spec
/// fails.
///
/// The listing alone decides both queries. `driver("nonexistent")` must succeed
/// with no match, because an entry that the listing rules out is never resolved.
/// `--candidates` with `driver(go.compile)` must name the lib's compile.
#[cfg(unix)]
#[test]
fn shipped_go_cdylib_listed_facts_decide_without_get() {
    use std::os::unix::fs::PermissionsExt;

    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("plugin-go.json");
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

    // By default a query confirms each match of the listing, which would run
    // the stub. `--candidates` prints the listing alone.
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

/// **When the create of a shipped plugin fails, the load fails with exit 1 and
/// the reason.** The error must cross to heph and be the error of the run. A log
/// line is not enough: it is lost if the host has not installed its log sink
/// before it calls `create`.
///
/// A malformed `walk_db` option always makes the create of the shipped go plugin
/// fail: the option decodes as a `PathBuf`, and a YAML sequence is not one. So
/// the plugin needs no code for this test.
#[test]
fn plugin_construction_failure_fails_the_load_exit_1() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("plugin-go.json");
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
        stderr.contains("starting the plugin \"go\"") && stderr.contains("walk_db"),
        "the create error must be the run's error: {}",
        describe(&out)
    );
}

/// `HEPH_LOG` selects a plugin's log line by the plugin's own target. The host
/// gives its filter to the cdylib, and the line comes back over the log sink. The
/// host must keep the target of the event. If it emits every plugin event as
/// `heph::plugin`, neither directive below selects the line.
///
/// The cdylib logs the line during its create (`HEPH_TEST_PLUGIN_FAULT=
/// create_log`), so the test also holds the load order. The host installs its
/// log sink and filter before it creates the plugin. Otherwise the line is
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

/// The checksum in the manifest protects the user from a changed library, which
/// would run in the process with full privileges. heph must refuse the library,
/// with an error, before it loads it. A linked test cannot cover this: it has no
/// manifest and no artifact to verify.
#[test]
fn manifest_checksum_mismatch_is_rejected() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("go");

    let manifest = ws.root().join("plugin-go.json");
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

/// `inspect def` makes the host call the oci plugin's `parse` across the ABI.
///
/// In `parse`, `docker_build` starts a process to ask buildx for its default
/// platform. The tokio linked into a cdylib is a *different instance* from the
/// host's, so `parse` must run on the plugin's own runtime. Off that runtime, the
/// use of the reactor panics, and a panic that unwinds into the C layer aborts
/// `heph` with a backtrace and no error. In-process tests cannot see this, because
/// they run on the host's runtime, which has a reactor.
///
/// Without docker the target cannot parse, and the test accepts that. It asserts
/// that the process exits with a clear error and not with a SIGABRT.
#[test]
fn shipped_oci_cdylib_parses_across_the_abi_without_aborting() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("oci");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("plugin-oci.json");
    let sum = sha256_file(&dylib).expect("hash oci cdylib");
    write_manifest(&manifest, "oci", &dylib, Some(&sum)).expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");

    // `platforms` is unset on purpose: only then does `parse` start a process,
    // to probe the builder.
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

    // An abort leaves no exit code (killed by SIGABRT) and prints the panic
    // message. Either one is the failure this test prevents.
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

    // With a builder the def resolves. Without one the probe fails and heph says
    // so. Both prove that the call crossed the ABI.
    assert!(
        out.status.success() || combined.contains("docker"),
        "expected a def or a docker-shaped failure, got: {}",
        describe(&out)
    );
}

/// The devenv cdylib loads across the ABI and its driver is reachable.
///
/// Every shipped cdylib has a load test here. A cdylib whose entries do not match
/// the host's fails only at load.
///
/// The test does not run a `devenv.runner` target, which needs `devenv` and a nix
/// evaluation. `crates/e2e/tests/e2e/devenv_runner.rs` covers that, behind an
/// opt-in. This test asserts what only the shipped artifact can show: the library
/// loads, and its driver is registered under the name that a BUILD file uses.
#[test]
fn shipped_devenv_cdylib_loads_and_registers_its_driver() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("devenv");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("plugin-devenv.json");
    let sum = sha256_file(&dylib).expect("hash devenv cdylib");
    write_manifest(&manifest, "devenv", &dylib, Some(&sum)).expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");

    ws.write(
        "pkg/BUILD",
        "target(name = \"runner\", driver = \"devenv.runner\", mode = \"wrap\")\n",
    )
    .expect("write BUILD");

    // `inspect def` parses the target and does not execute it, so this calls the
    // driver across the ABI and does not run devenv.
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
/// cache backends) export no driver, so no test above reaches them. When a
/// workspace configures one, it loads, passes its ABI check and builds its
/// components, and a target still runs beside it. The cache tests call the
/// backends themselves across the ABI.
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

/// A release of a shipped plugin, as CI makes one: the shipped heph packs the `plugin.json` of the
/// plugin's crate with the built library, and loads what it published.
#[test]
fn a_shipped_cdylib_is_packed_and_loaded() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dev = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugin-k8s-cdylib");
    let manifest = std::fs::read_to_string(dev.join("plugin.json")).expect("read plugin.json");
    ws.write("k8s/plugin.json", &manifest).expect("write it");
    let (os, arch) = common::host_os_arch();
    for (o, a, ext) in [
        ("darwin", "arm64", "dylib"),
        ("linux", "amd64", "so"),
        ("linux", "arm64", "so"),
    ] {
        let to = format!("k8s/plugin-k8s_{o}_{a}.{ext}");
        if (o, a) == (os, arch) {
            std::fs::copy(dist.plugin("k8s"), ws.root().join(to)).expect("copy the library");
        } else {
            // `pack` opens only the library of this platform.
            ws.write(to, "another platform's").expect("a stand-in");
        }
    }
    let pack = "tool plugin pack k8s --out released --version 1.2.3";
    let pack: Vec<_> = pack.split(' ').collect();
    let out = ws.run(&dist, &pack).expect("run");
    assert!(out.status.success(), "{}", describe(&out));

    let manifest = ws.root().join("released/plugin-k8s.json");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");
    for (args, says) in [
        (["tool", "plugin", "list"].as_slice(), "k8s  1.2.3\n"),
        (&["inspect", "functions"], "k8s.exec_credential("),
    ] {
        let out = ws.run(&dist, args).expect("run");
        assert!(out.status.success(), "{}", describe(&out));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains(says), "no {says}: {}", describe(&out));
    }
}

/// Load a shipped cdylib under manifest name `name`, with `options` (YAML
/// lines under `options:`, already indented, or empty).
fn load_as(ws: &Workspace, dist: &Dist, plugin: &str, name: &str, options: &str) {
    let dylib = dist.plugin(plugin);
    assert!(dylib.is_file(), "missing {}", dylib.display());
    let manifest = ws.root().join(format!("plugin-{plugin}.json"));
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

/// **A cdylib's namespace is its manifest's `name`.** The library reports no
/// name: the same go cdylib loaded as `go` answers `heph.go.*`, and loaded as
/// `gopher` answers `heph.gopher.*`. A manifest name that is not a valid
/// `heph.<name>` segment fails the load. The error has the name, the rule and
/// the manifest.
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
    let manifest = ws.root().join("plugin-go.json");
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

/// Each driver of a shipped cdylib answers to its `<plugin>.<local>` name, and
/// its flat name (`go_format`) is an unknown driver. The `bootstrap` tests of the
/// root crate hold the names of the builtin drivers.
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
                // These three never had a flat name. The rows check that the
                // shipped cdylib registers them.
                ("go.lint_facts", "go_lint_facts"),
                ("go.lint_std_facts", "go_lint_std_facts"),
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
                // These two never had a flat name. The rows check that the
                // shipped cdylib registers them.
                ("oci.exists", "oci_exists"),
                ("oci.tag", "oci_tag"),
            ],
        ),
        ("devenv", "", &[("devenv.runner", "devenv_runner")]),
    ];
    for (plugin, options, names) in rows {
        let ws = Workspace::new().expect("workspace");
        load_as(&ws, &dist, plugin, plugin, options);
        // One target per name. `inspect def` calls each driver's `parse` and runs
        // nothing. A config error is fine, because it comes from the driver, but
        // "driver not found" means that the name is not registered.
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

/// Compile `src` with the system C compiler as the library of plugin `name`,
/// in `ws`.
///
/// The alternatives cost more than they are worth: a checked-in binary per
/// platform, or a whole fixture crate staged with the release artifacts.
fn compile_plugin(
    ws: &Workspace,
    name: &str,
    src: &std::path::Path,
    flags: &[String],
) -> std::path::PathBuf {
    let dylib = ws
        .root()
        .join(format!("plugin-{name}.{}", common::DYLIB_EXT));
    let cc = std::process::Command::new(std::env::var("CC").unwrap_or_else(|_| "cc".into()))
        .args(["-shared", "-fPIC"])
        .args(flags)
        .arg("-o")
        .arg(&dylib)
        .arg(src)
        .output()
        .expect("run the C compiler (the fixture needs one: set CC)");
    assert!(cc.status.success(), "build fixture: {}", describe(&cc));
    dylib
}

/// Compiles `source` as the library of plugin `name`, writes its manifest, and
/// asserts that heph refuses to load it with exit 1. Returns the library, the
/// manifest and what heph writes to stderr.
///
/// The manifest's `requires` is written by hand and not probed, because the probe
/// refuses the library as the load does.
fn refused(
    ws: &Workspace,
    name: &str,
    source: &str,
) -> (std::path::PathBuf, std::path::PathBuf, String) {
    let src = ws.root().join(format!("{name}.c"));
    std::fs::write(&src, source).expect("write fixture source");
    let dylib = compile_plugin(ws, name, &src, &[]);
    let manifest = ws.root().join(format!("plugin-{name}.json"));
    let requires = serde_json::json!({"protocol": [1, 1]});
    common::write_manifest_declaring(&manifest, name, &dylib, None, &requires, &["drivers"])
        .expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");
    let mut cmd = ws.cmd(&Dist::locate(), &["inspect", "functions"]);
    let out = cmd.output().expect("run");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    (dylib, manifest, said)
}

/// **A library with only an entry that this heph does not know: exit 1, and the
/// message says to upgrade heph.** The engine's `protocol_library` tests cover
/// the messages for the other libraries that do not load.
#[test]
fn a_plugin_for_a_newer_heph_is_refused() {
    let ws = Workspace::new().expect("workspace");
    let (_, manifest, said) = refused(&ws, "later", "void heph_plugin_connect_2(void) {}\n");
    assert_contains_all(
        &said,
        &[
            "plugin \"later\" e2e (manifest ",
            &in_message(&ws, &manifest),
            ") needs a newer heph than this one. Upgrade heph, or use an older release of \"later\".",
        ],
    );
}

/// **A library with only the entries from before the plugin protocol: exit 1,
/// from a load and from the probe, and neither calls it.** Each function of the
/// library ends the process with a signal, so a call would show.
#[test]
fn a_plugin_built_before_the_protocol_is_refused() {
    let ws = Workspace::new().expect("workspace");
    let (dylib, _, said) = refused(
        &ws,
        "old",
        "#include <stdlib.h>\n\
         const char *heph_plugin_abi_semver(void) { abort(); }\n\
         void heph_plugin_create(void) { abort(); }\n",
    );
    let loaded = "plugin \"old\" e2e: its manifest says protocol 1 to 1, its library was built \
                  before heph's plugin protocol. Use another release of \"old\", or report this to \
                  its author. If you build it yourself, rebuild and repack it.";
    assert_contains_all(&said, &[loaded]);

    let probed = common::probe_native(&dylib, None).expect_err("it is old");
    let probed = format!("{probed:#}");
    assert_contains_all(
        &probed,
        &[
            "exit status: 1",
            "plugin \"plugin_old\" (",
            ") was built before heph's plugin protocol. Install a newer release of \
             \"plugin_old\", or rebuild it.",
        ],
    );
}

/// **A plugin that says "cancelled" when nobody cancelled has failed: exit 1,
/// not 130.** If heph believed it, heph would end as if the user had stopped it,
/// and would not report the failure. The plugin is `fixture/cancels.c`.
#[test]
fn a_plugin_that_says_cancelled_exits_1() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crates directory");

    // The digest of protocol number 1, as the bytes of a C string.
    let ledger = std::fs::read_to_string(crates.join("plugin-abi/protocol/ledger.txt"))
        .expect("read the ledger");
    let digest = ledger
        .lines()
        .find_map(|line| line.strip_prefix("1 "))
        .and_then(|line| line.split(' ').next())
        .expect("protocol number 1 in the ledger");
    let digest: String = hex::decode(digest)
        .expect("a digest in hex")
        .iter()
        .map(|byte| format!("\\x{byte:02x}"))
        .collect();
    let include = crates.join("plugin-abi/include");
    let dylib = compile_plugin(
        &ws,
        "cancels",
        &crates.join("bin-e2e/fixture/cancels.c"),
        &[
            format!("-I{}", include.display()),
            format!("-DDIGEST=\"{digest}\""),
        ],
    );

    let manifest = ws.root().join("plugin-cancels.json");
    let requires = serde_json::json!({"protocol": [1, 1]});
    common::write_manifest_declaring(
        &manifest,
        "cancels",
        &dylib,
        None,
        &requires,
        &["providers"],
    )
    .expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");

    let out = run_app(&ws, &dist, &["run", "//app:t"], &[]);
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_contains_all(
        &String::from_utf8_lossy(&out.stderr),
        &["✗ //app:t", "giving up: cancelled", "1 failed: //app:t"],
    );
}

fn assert_contains_all(stderr: &str, wants: &[&str]) {
    for want in wants {
        assert!(stderr.contains(want), "missing {want:?}: {stderr}");
    }
}

/// `path` as heph's own messages print it: a path under the workspace is relative
/// to it. A log line keeps the path absolute.
fn in_message(ws: &Workspace, path: &std::path::Path) -> String {
    path.strip_prefix(ws.root())
        .expect("a fixture under the workspace")
        .display()
        .to_string()
}

/// **The release binary hands a real cdylib driver its allotment.**
///
/// `RunRequest.allotment` carries the allotment over the plugin protocol into
/// the cdylib's own managed layer. `convert/run/tests.rs` proves the encoding.
/// Only a real `dlopen` proves that the host fills the field and that the
/// plugin's copy of the SDK reads it. The test cdylib's `allot` driver writes
/// what it was told into its output: each granted pool as `<pool>=<amount>`, or
/// `told-nothing`.
///
/// Both rows run under `-j 2`. `cpu: 2` with `memory: "1G"` is told both.
/// `cpu: 16` is clamped to the capacity and told 2. It is told no memory, because
/// it reserved none.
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

/// **A real cdylib from a `core.native` manifest loads from the plugin store**,
/// from a plain asset and from a `zstd` one. Each is a relative url beside a
/// `path:` manifest, so heph verifies its checksum, decodes it, stores it, and
/// `dlopen`s the stored copy. Only a real `dlopen` of the stored bytes proves
/// that the store gives the loader a usable library: its mode, its name and the
/// decoded bytes.
///
/// A manifest whose `entries` list fewer kinds than the library returns is
/// refused: a host must return exactly the kinds that its entries list.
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
                    "host": {"name": "core.native", "requires": probe.requires},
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
                &probe.requires,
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
            stdout.contains("entrypoint_test  e2e\n"),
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

    // `entries` lists one kind fewer than the library returns. This needs the gh
    // library, which returns several kinds: the test cdylib returns only drivers.
    let lib = dist.plugin("gh");
    assert!(lib.is_file(), "missing {}", lib.display());
    let probe = common::probe_native(&lib, None).expect("probe the gh cdylib");
    let kinds: Vec<&str> = probe.kinds.iter().map(String::as_str).collect();
    let Some((dropped, listed)) = kinds.split_last().filter(|(_, rest)| !rest.is_empty()) else {
        panic!("the gh cdylib must return at least two kinds: {kinds:?}");
    };
    let ws = Workspace::new().expect("workspace");
    let manifest = ws.root().join("plugin-gh.json");
    let sum = sha256_file(&lib).expect("hash gh cdylib");
    common::write_manifest_declaring(&manifest, "gh", &lib, Some(&sum), &probe.requires, listed)
        .expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");
    // Not `tool plugin list`, which lists such a plugin as failed and exits 0.
    let out = ws.run(&dist, &["inspect", "functions"]).expect("run");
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
/// The test cdylib's `hostpaths` driver declares the path its target names and
/// writes `run=<nanoseconds>`. Equal bytes mean a cache hit, and new bytes mean a
/// re-run. A second run hits. After the path is deleted, the entry is stale and
/// the target runs again.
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

/// **A third-party presenter crosses a real `dlopen`, and the host checks its
/// declaration.** The plugin loads with the test cdylib's `vault` presenter. When
/// the presenter also declares `PATH`, which the host reserves, the load is
/// refused at registration, before any presentation can use it. The error names
/// the presenter's component and `PATH`.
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

/// **The host removes the credential material that it holds from a cdylib's log
/// lines.** The run acquires the material after the plugin loaded. The test
/// cdylib's `fault` driver logs it on the second line of a two-line event, as a
/// careless plugin would. The host replaces it in the forwarded event. The first
/// line holds no material and is kept, which proves that the event reached
/// stderr.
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

/// The `protoc` asset: a tool whose output proves that it ran.
const PROTOC: &str = "#!/bin/sh\necho protoc-ran\n";

/// A ustar archive of one regular file `name` (mode 0644) that holds `data`, as a
/// release would ship it. It is written by hand because this crate links no tar
/// writer, and a host `tar` may add entries of its own (macOS's AppleDouble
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
            "host": {"name": "core.native", "requires": probe.requires},
            // The entries must list every kind that the library returns. The
            // probe reports them.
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

/// **A real cdylib reads its own files.**
///
/// The test cdylib's `assets` driver asks the host for `templates` and
/// `protoc` over the plugin interface, reads `greeting.txt` through the verified
/// `PluginTree`, and runs `protoc` from its asset through `execrunner`. Its def
/// hash holds the digests of the files and never a path. So two workspaces with
/// different paths, homes and stores give one `hashin`.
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
}

/// **One manifest has a real cdylib's drivers and Starlark functions.** The
/// `core.native` host runs the `drivers` entry from the test cdylib, which it
/// `dlopen`s in place. The `buildfile.starlark` host runs the `functions` entry.
/// Both assets are `local`. A BUILD file calls `heph.entrypoint_test.app(...)`,
/// which declares a target on the cdylib's `allot` driver, and the target runs
/// there. Only a real `dlopen` proves that the two hosts of one manifest work
/// together: the driver that the Starlark function names exists only once the
/// library is loaded.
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
    // The entries of `core.native` must list every kind that the library
    // returns. The probe reports them. `functions` run on the Starlark host.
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
            "host": {"name": "core.native", "requires": probe.requires},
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
/// heph starts with a soft `RLIMIT_NOFILE` of 256, macOS's default. It runs a
/// target that depends on 300 distinct lazy assets of the test cdylib. heph
/// fetches every asset and holds it while the target is staged, and none fails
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
            "host": {"name": "core.native", "requires": probe.requires},
            // The entries must list every kind that the library returns. The
            // probe reports them.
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

/// A panic in plugin code is the error of the call. std's panic hook must not
/// write its raw `thread '…' panicked at <file>:<line>` to stderr.
fn assert_no_raw_hook_output(out: &Output) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("panicked at"),
        "the panic hook's raw output reached stderr: {}",
        describe(out)
    );
}

/// **When a driver's `config()` panics while the cdylib is created, heph exits
/// 1, never 134 (an abort).** The cdylib asks its drivers for their names, so the
/// create panics, and the load fails with that panic.
#[test]
fn cdylib_config_panic_exits_1() {
    let out = run_fault("config");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_no_raw_hook_output(&out);
    assert_contains_all(
        &String::from_utf8_lossy(&out.stderr),
        &[
            "starting the plugin \"entrypoint_test\"",
            "fault: config exploded",
        ],
    );
}

/// **When the create of a cdylib panics, heph exits 1, never 134 (an abort).**
/// The error names the plugin and the panic's payload. The SDK catches the panic,
/// and std's panic hook prints nothing raw.
#[test]
fn cdylib_create_panic_exits_1() {
    let out = run_fault("create_panic");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_no_raw_hook_output(&out);
    assert_contains_all(
        &String::from_utf8_lossy(&out.stderr),
        &[
            "starting the plugin \"entrypoint_test\"",
            "panicked during create: fault: create_panic exploded",
        ],
    );
}

/// **When the create of a cdylib returns an error, the load fails with exit 1
/// and that error.** Otherwise the plugin would load with no drivers, and the run
/// would fail later on "unknown driver".
#[test]
fn cdylib_create_error_fails_load_exit_1() {
    let out = run_fault("create_error");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_contains_all(
        &stderr,
        &[
            "starting the plugin \"entrypoint_test\"",
            "fault: create failed",
        ],
    );
    assert!(!stderr.contains("unknown driver"), "{}", describe(&out));
}

/// **A panic in a cdylib driver's `run` fails the target.** The error names the
/// plugin, the driver as `<plugin>.<local>` and the payload. Without this, the run
/// stream ends with no result.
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

/// **A panic in a cdylib driver's `parse` fails the target.** The error names the
/// driver as `<plugin>.<local>`, and the raw output of the panic hook does not
/// reach stderr.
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

/// `heph run <addr>` in a workspace of the test cdylib, whose provider panics in
/// `call`. The cdylib exports that provider only under
/// `HEPH_TEST_PLUGIN_FAULT=get|probe`. heph must exit 1 with an error that names
/// the plugin, the provider and the payload, and std's panic hook must print
/// nothing raw.
fn assert_provider_panic_is_the_calls_error(call: &str, addr: &str, during: &str) {
    let dist = Dist::locate();
    let ws = entrypoint_workspace(
        &dist,
        "target(name = \"t\", driver = \"entrypoint_test.fault\")\n",
    );
    // Under `HEPH_TEST_PLUGIN_FAULT=get|probe` the library also returns a
    // provider, and a host must return exactly the kinds that its entries list.
    // The probe runs without the fault and does not report the provider, so the
    // manifest adds it.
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
        &probe.requires,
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

/// **A panic in a cdylib provider's `get` is the error of that `get`.** It names
/// the plugin, and heph exits 1. The engine asks the buildfile provider first,
/// which has no `//app:gone`, and then the cdylib's.
#[test]
fn cdylib_provider_get_panic_is_the_gets_error() {
    assert_provider_panic_is_the_calls_error("get", "//app:gone", "get(//app:gone)");
}

/// As [`cdylib_provider_get_panic_is_the_gets_error`], for `probe`, which the
/// engine calls on the target's package before its `get`.
#[test]
fn cdylib_provider_probe_panic_is_the_probes_error() {
    assert_provider_panic_is_the_calls_error("probe", "//app:t", "probe(app)");
}

/// As [`cdylib_parse_panic_no_raw_hook_output_driver_named`], for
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
