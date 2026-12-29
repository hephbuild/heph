//! heph's supervisor of processes, which a plugin's library may need as soon as it is opened.

use super::*;
use hproc::process_supervisor::{init_with_exe, sidecar_pid};
use std::os::unix::fs::PermissionsExt as _;

/// The program that the process of [`the_supervisor_runs_before_a_library_is_opened`] has as its
/// supervisor. Without it, [`a_library_that_is_not_there`] does nothing.
const SUPERVISOR: &str = "PLUGIN_RUNTIME_TEST_SUPERVISOR";

/// heph starts its supervisor with its first process, and has none here. There is no such library, so
/// the load ends where it would be opened: what runs by then ran before that.
#[test]
fn a_library_that_is_not_there() {
    let Some(exe) = std::env::var_os(SUPERVISOR) else {
        return;
    };
    init_with_exe(exe.into()).expect("a supervisor");
    assert_eq!(sidecar_pid(), None, "it is started only once it is needed");
    let home = tempfile::tempdir().expect("heph's home");
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let missing = home.path().join("missing.so");
    let handle = runtime.handle().clone();
    let why = load(&missing, &given("fixture", home.path()), handle);
    let why = why.expect_err("there is no such library");
    assert!(format!("{why:#}").contains("missing.so"), "{why:#}");
    assert!(sidecar_pid().is_some(), "the library was opened first");
}

/// A library runs code as it is opened, and may start a process from there. heph can end that one with
/// itself only if its supervisor runs by then. It is one for the whole process, so this has its own.
#[test]
fn the_supervisor_runs_before_a_library_is_opened() {
    let dir = tempfile::tempdir().expect("a directory");
    let exe = dir.path().join("supervisor");
    // As `heph __supervisor --ipc-fd N`, as far as heph sees: it is there until heph's end closes.
    let script = "#!/bin/sh\neval \"exec cat <&$3 >/dev/null\"\n";
    std::fs::write(&exe, script).expect("a script");
    let executable = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(&exe, executable).expect("a program");
    let ran = Command::new(std::env::current_exe().expect("this test's path"))
        .args(["--exact", "supervisor::a_library_that_is_not_there"])
        .env(SUPERVISOR, &exe)
        .env_remove("heph_DISABLE_REAPER")
        .stdin(Stdio::null())
        .output()
        .expect("running one test");
    let out = String::from_utf8_lossy(&ran.stdout);
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{out}{said}");
    assert!(out.contains("1 passed"), "{out}");
}
