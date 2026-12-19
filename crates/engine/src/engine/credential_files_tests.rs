//! A run's rewritable credential files (R-D9) and its teardown: atomic
//! replacement under the run's file mutex, `EBUSY` as a pinned snapshot, and
//! a teardown that a write lands wholly before or not at all (R-I4).

use super::*;
use crate::engine::credential_store::{ensure_private_dir, write_private_file};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

// `CredentialTeardown::none` allocating nothing (R-I14) is tested in
// `crates/engine/tests/teardown_alloc.rs`: the counting global allocator it
// needs gets a test binary of its own.

#[test]
fn rename_ebusy_becomes_snapshot_only_file_pinned() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let pinned = tmp.path().join("a").join("token");
    let free = tmp.path().join("b").join("token");
    for path in [&pinned, &free] {
        write_private_file(path, b"old").expect("seed");
    }
    let files = Arc::new(RunFiles::default());
    let refused = Arc::new(AtomicUsize::new(0));
    files.set_before_rename({
        let pinned = pinned.clone();
        let refused = Arc::clone(&refused);
        move |path| {
            if path == pinned {
                refused.fetch_add(1, Ordering::Relaxed);
                return Err(std::io::Error::from_raw_os_error(libc::EBUSY));
            }
            Ok(())
        }
    });
    let both = || {
        let (pinned, free) = (pinned.clone(), free.clone());
        move |_: &mut [CredentialFiles]| {
            Ok(vec![(free, b"new".to_vec()), (pinned, b"new".to_vec())])
        }
    };

    assert_eq!(
        files.write_blocking(both()).expect("write"),
        FilesWritten::Written {
            replaced: vec![free.clone()],
            snapshot_only: vec![(pinned.clone(), SnapshotReason::FilePinned)],
            runner_pins: false,
        },
        "EBUSY is a typed snapshot outcome, not an error, and the other file is still written"
    );
    assert_eq!(std::fs::read(&pinned).expect("read"), b"old");
    assert_eq!(std::fs::read(&free).expect("read"), b"new");

    // Reported once, then never rewritten again.
    assert_eq!(
        files.write_blocking(both()).expect("write"),
        FilesWritten::Written {
            replaced: vec![free.clone()],
            snapshot_only: Vec::new(),
            runner_pins: false,
        }
    );
    assert_eq!(refused.load(Ordering::Relaxed), 1);
    assert_eq!(std::fs::read(&pinned).expect("read"), b"old");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn teardown_during_a_write_leaves_no_file_and_no_dir() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().join("auth");
    let dir = root.join("cred");
    ensure_private_dir(&dir).expect("dir");
    let token = dir.join("token");
    write_private_file(&token, b"old").expect("seed");

    let mut teardown = CredentialTeardown::at(root.clone());
    let files = Arc::clone(teardown.run_files());
    let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = parking_lot::Mutex::new(release_rx);
    files.set_before_rename(move |_| {
        reached_tx.send(()).expect("the test waits for the rename");
        release_rx
            .lock()
            .recv()
            .expect("the test releases the rename");
        Ok(())
    });

    let write = tokio::spawn({
        let files = Arc::clone(&files);
        let token = token.clone();
        async move {
            files
                .write(move |_| Ok(vec![(token, b"new".to_vec())]))
                .await
        }
    });
    hcore::blocking::run(move || reached_rx.recv())
        .await
        .expect("the write reached its rename");

    // Teardown waits on the files' mutex while the write holds it.
    let torn = tokio::spawn(hcore::blocking::run(move || drop(teardown)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !torn.is_finished(),
        "teardown must wait for the write in progress"
    );
    assert_eq!(std::fs::read(&token).expect("read"), b"old");

    release_tx.send(()).expect("release");
    let written = write.await.expect("join").expect("write");
    assert_eq!(
        written,
        FilesWritten::Written {
            replaced: vec![token.clone()],
            snapshot_only: Vec::new(),
            runner_pins: false,
        }
    );
    tokio::time::timeout(Duration::from_secs(30), torn)
        .await
        .expect("teardown finishes once the write has")
        .expect("join");
    assert!(
        !root.exists(),
        "teardown removes the directory a write landed in"
    );

    // A write that comes after teardown writes nothing, and brings no
    // directory back.
    let after = files
        .write({
            let token = token.clone();
            move |_| Ok(vec![(token, b"newer".to_vec())])
        })
        .await
        .expect("write");
    assert_eq!(after, FilesWritten::Closed);
    assert!(!root.exists());
}

#[test]
fn a_failed_rename_keeps_the_old_file_and_stops_the_write() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let first = tmp.path().join("a");
    let second = tmp.path().join("b");
    write_private_file(&first, b"old").expect("seed");
    write_private_file(&second, b"old").expect("seed");
    let files = RunFiles::default();
    files.set_before_rename({
        let first = first.clone();
        move |path| {
            if path == first {
                return Err(std::io::Error::from_raw_os_error(libc::EACCES));
            }
            Ok(())
        }
    });
    let res = files.write_blocking({
        let (first, second) = (first.clone(), second.clone());
        move |_| Ok(vec![(second, b"new".to_vec()), (first, b"new".to_vec())])
    });
    assert!(
        res.is_err(),
        "a rename failure other than EBUSY is an error"
    );
    // Path order: `a` came first and failed, so `b` was never written.
    assert_eq!(std::fs::read(&first).expect("read"), b"old");
    assert_eq!(std::fs::read(&second).expect("read"), b"old");
}
