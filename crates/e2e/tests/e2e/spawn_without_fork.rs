//! On macOS an ordinary target's process is started without copying heph's
//! memory (`crates/proc/src/proc_exec/posix_macos.rs`). Nothing but the time a
//! large build takes shows it when one is not, so this counts the `fork`s.

use crate::common::Workspace;
use std::cell::Cell;

thread_local! {
    /// Of this test's thread: other tests of this binary fork too. The runtime
    /// has one thread, so the drivers spawn on it.
    static FORKS: Cell<usize> = const { Cell::new(0) };
}

extern "C" fn count() {
    FORKS.set(FORKS.get() + 1);
}

#[tokio::test]
async fn an_ordinary_target_is_started_without_a_fork() {
    // SAFETY: the handler only touches a thread-local without a destructor.
    assert_eq!(unsafe { libc::pthread_atfork(Some(count), None, None) }, 0);
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"
target(name = "bash", driver = "bash", run = "echo true > $OUT; chmod +x $OUT", out = "tool")
target(name = "exec", driver = "exec", run = ["touch", "o"], out = "o")
target(name = "relative", driver = "exec", run = ["./tool"], deps = ["//p:bash"])
"#,
    );
    for (target, forks) in [
        ("//p:bash", 0),
        ("//p:exec", 0),
        // `std` has to start this one. That it is seen shows that the others
        // would be.
        ("//p:relative", 1),
    ] {
        FORKS.set(0);
        ws.run(target).await.expect("run");
        assert_eq!(FORKS.get(), forks, "forks to run {target}");
    }
}
