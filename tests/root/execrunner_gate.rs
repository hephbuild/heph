//! Checks that every subprocess heph spawns goes through `hexecrunner`.
//!
//! That is how a target moves into another execution environment by naming a
//! runner, and how the runner's identity reaches the cache key. A driver that
//! calls `proc_exec::spawn`/`output` directly gets neither. It still works and
//! passes its own tests, but it silently ignores the runner its target asked
//! for, and nothing else in the tree notices.
//!
//! A driver may import `proc_exec`: it builds a `proc_exec::Spec`, which is the
//! type `hexecrunner` takes. It must not *start a process* itself.
//!
//! The scan covers `src/` of each workspace member. The tests of `crates/proc`
//! and the root `tests/` files exercise `proc_exec` itself, and are not
//! production spawn sites.
//!
//! The scan is cheap on purpose: a directory walk and some string work, no
//! build.

use std::path::{Path, PathBuf};

pub(crate) fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

/// Members allowed to start a process directly.
///
/// `crates/execrunner` is the only one: it applies the runner's rewrite first,
/// then starts the process.
///
/// `crates/proc` is deliberately not listed. It *is* `proc_exec`, so it refers
/// to its own entry points unqualified (`imp::spawn`) and never writes the
/// pattern this gate looks for. If it ever does, look at why before you exempt
/// it.
const SPAWN_ALLOWED: &[&str] = &["crates/execrunner"];

/// The paths in the root manifest's `workspace.members` array.
///
/// Read from the manifest rather than hardcoded, as in `lint_gate.rs`: a copy
/// of the list would miss new crates, which are the ones to catch.
pub(crate) fn workspace_members(manifest: &str) -> Vec<String> {
    let after = manifest
        .split_once("members = [")
        .map(|(_, rest)| rest)
        .expect("root Cargo.toml has a workspace.members array");
    let list = after
        .split_once(']')
        .map(|(list, _)| list)
        .expect("workspace.members array is closed");
    let members: Vec<String> = list
        .split(',')
        .map(|entry| entry.trim().trim_matches('"').to_string())
        .filter(|entry| !entry.is_empty())
        .collect();
    // Each gate that scans the members would pass on what a changed layout
    // leaves of them.
    assert!(
        members.iter().any(|member| member == "crates/engine"),
        "crates/engine is no member in {members:?}"
    );
    members
}

/// `files`, which a gate is about to scan: a gate that finds no source of the
/// engine finds no offender either, and passes.
pub(crate) fn with_the_engine(files: Vec<PathBuf>) -> Vec<PathBuf> {
    let engine = repo_root().join("crates/engine/src/engine/mod.rs");
    assert!(files.contains(&engine), "scans {} files only", files.len());
    files
}

/// Every `.rs` file under `dir`, recursively.
pub(crate) fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The direct-spawn entry points. `proc_exec::Spec` and the other types are
/// deliberately absent: constructing a spec is what a driver is meant to do.
const DIRECT_SPAWN: &[&str] = &["proc_exec::spawn(", "proc_exec::output("];

#[test]
fn no_workspace_member_spawns_outside_the_exec_runner_seam() {
    let root = repo_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let members = workspace_members(&manifest);
    assert!(
        members.len() > 10,
        "parsed only {} workspace members — the manifest layout changed and this \
         gate is now scanning almost nothing",
        members.len()
    );

    let mut offenders: Vec<String> = Vec::new();
    for member in &members {
        if SPAWN_ALLOWED.contains(&member.as_str()) {
            continue;
        }
        let src = root.join(member).join("src");
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        for file in files {
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            for (n, line) in text.lines().enumerate() {
                // A line that only mentions the call in prose is not a call.
                let code = line.split_once("//").map_or(line, |(code, _)| code);
                if DIRECT_SPAWN.iter().any(|pat| code.contains(pat)) {
                    let rel = file.strip_prefix(&root).unwrap_or(&file);
                    offenders.push(format!("{}:{}", rel.display(), n + 1));
                }
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "these spawn a process outside the exec-runner seam, so a target's \
         `runner` would be silently ignored there:\n  {}\n\nUse \
         `hexecrunner::spawn`/`spawn_io`/`output` with a `RunnerRef`. If the \
         call is a host tool the driver invokes for itself rather than the \
         target's command, `RunnerRef::local()` is correct and still goes \
         through the seam.",
        offenders.join("\n  ")
    );
}

/// A credential source starts no process itself. It asks the `SourceContext` it
/// is given, whose `run_command` the engine implements over `hexecrunner`.
///
/// The member scan above already refuses a direct spawn in any crate. The rule
/// for the sources is stricter: they may not use any other process API either
/// (std, tokio, `hexecrunner` itself). This test also checks that the engine's
/// side of the context goes through `hexecrunner`.
#[test]
fn run_command_goes_through_execrunner() {
    let root = repo_root();
    const SPAWNS: &[&str] = &[
        "proc_exec::",
        "hexecrunner::",
        "std::process",
        "tokio::process",
        "Command::new(",
    ];
    let sources = root.join("crates/builtins/src/plugincredential/sources.rs");
    let text = std::fs::read_to_string(&sources).expect("read the auth plugin's sources");
    let code: String = text
        .lines()
        .map(|l| l.split_once("//").map_or(l, |(code, _)| code))
        .collect::<Vec<_>>()
        .join("\n");
    let spawns: Vec<&&str> = SPAWNS.iter().filter(|p| code.contains(**p)).collect();
    assert!(
        spawns.is_empty(),
        "crates/builtins/src/plugincredential/sources.rs reaches a process API \
         ({spawns:?}); a source runs its command through `SourceContext::run_command`"
    );
    assert!(
        code.contains(".run_command("),
        "the exec source no longer asks `run_command`; this check now proves nothing"
    );

    // The engine's `SourceContext::run_command` runs the command through
    // `hexecrunner`, with the source's runner: the command flight's context
    // passes it to `run_flight_command`, which calls `hexecrunner`. (The
    // probe's context refuses to run a command at all.)
    let engine = std::fs::read_to_string(root.join("crates/engine/src/engine/credential.rs"))
        .expect("read the engine's credential module");
    // The body of the item that starts at `marker`, up to the closing brace
    // at `indent`.
    let body_of = |marker: &str, indent: &str| -> Option<String> {
        let (_, rest) = engine.split_once(marker)?;
        let end = format!("\n{indent}}}\n");
        Some(
            rest.split_once(end.as_str())
                .map_or(rest, |(b, _)| b)
                .to_owned(),
        )
    };
    let ctx = body_of("impl SourceContext for FlightSourceCtx", "").expect(
        "crates/engine/src/engine/credential.rs has no `impl SourceContext for \
         FlightSourceCtx`: the context a source runs its command in was renamed or \
         moved; point this gate at its successor",
    );
    let run_command = ctx
        .split_once("async fn run_command(")
        .map(|(_, rest)| rest.split_once("\n    }\n").map_or(rest, |(b, _)| b))
        .expect("FlightSourceCtx implements `run_command`");
    assert!(
        run_command.contains("run_flight_command("),
        "FlightSourceCtx::run_command no longer calls `run_flight_command`; point \
         this gate at the function that now carries the command to hexecrunner"
    );
    let body = body_of("async fn run_flight_command(", "    ").expect(
        "the engine's `run_flight_command` was renamed or moved; point this gate \
         at the function behind FlightSourceCtx::run_command",
    );
    assert!(
        body.contains("hexecrunner::output(") && body.contains("RunnerRef::"),
        "run_flight_command, behind the sources' `run_command`, no longer goes \
         through hexecrunner with the source's runner"
    );
}

/// A member that does not spawn must leave the allowlist. Otherwise the gate
/// would not see a direct spawn that somebody adds to it later.
#[test]
fn the_spawn_allowlist_is_minimal() {
    let root = repo_root();
    for member in SPAWN_ALLOWED {
        let src = root.join(member).join("src");
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        let spawns = files.iter().any(|f| {
            std::fs::read_to_string(f)
                .map(|t| DIRECT_SPAWN.iter().any(|pat| t.contains(pat)))
                .unwrap_or(false)
        });
        assert!(
            spawns,
            "`{member}` is on the direct-spawn allowlist but no longer spawns \
             anything — drop it from SPAWN_ALLOWED so the gate keeps meaning \
             what it says"
        );
    }
}
