//! `heph run` transfers a selected target's outputs only when a flag reads
//! them (`--cat-out`, `--list-out`, `--copy-out`).
//!
//! On a fully cached CI run, every selected target is a remote hit. A command
//! that asks for all of their outputs downloads every one of those blobs into
//! the local cache, and nothing reads them. For 91 OCI images, each with its
//! base's layers in its archive, that takes minutes on a run with nothing to
//! build.
//!
//! Drives the built `heph` binary, because the command chooses what to fetch.
//! The engine fetches exactly what the command asks for.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Ws {
    dir: tempfile::TempDir,
    home: tempfile::TempDir,
    remote: tempfile::TempDir,
}

impl Ws {
    /// A workspace with a writable `file://` remote cache and one target whose
    /// output differs on every execution, so a rebuild is told apart from a hit
    /// by its bytes.
    fn new() -> Self {
        let ws = Self {
            dir: tempfile::tempdir().expect("tempdir"),
            home: tempfile::tempdir().expect("home"),
            remote: tempfile::tempdir().expect("remote"),
        };
        std::fs::write(
            ws.dir.path().join(".hephconfig"),
            format!(
                "plugins:\n  - builtin: buildfile\n    options:\n      patterns:\n        - BUILD\n  \
                 - builtin: bash\ncaches:\n  r:\n    uri: file://{}\n    read: true\n    write: true\n",
                ws.remote.path().display()
            ),
        )
        .expect("write config");
        std::fs::write(
            ws.dir.path().join("BUILD"),
            r#"target(name = "t", driver = "bash", run = ["echo $RANDOM$RANDOM$RANDOM > $OUT"], out = "t.txt")"#,
        )
        .expect("write BUILD");
        ws
    }

    fn run(&self, args: &[&str]) -> Output {
        let out = self.try_run(args);
        assert!(out.status.success(), "heph {args:?}: {}", describe(&out));
        out
    }

    /// Runs `heph`, which must fail, and returns its stderr.
    fn refused(&self, args: &[&str]) -> String {
        let out = self.try_run(args);
        assert!(!out.status.success(), "heph {args:?}: {}", describe(&out));
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    fn try_run(&self, args: &[&str]) -> Output {
        Command::new(PathBuf::from(env!("CARGO_BIN_EXE_heph")))
            .args(args)
            .current_dir(self.dir.path())
            .env("HOME", self.home.path())
            .env("HEPH_CWD", self.dir.path())
            .env("HEPH_NO_SELF_UPDATE", "1")
            .env("HEPH_DISABLE_TELEMETRY", "1")
            .env("HEPH_ADDED_CAS", "off")
            .stdin(Stdio::null())
            .output()
            .expect("run heph")
    }

    /// Drops the local cache: the next run starts as a fresh CI runner does,
    /// with only the remote warm.
    fn drop_local_cache(&self) {
        std::fs::remove_dir_all(self.dir.path().join(".heph")).expect("remove local cache");
    }

    /// The remote's one output blob: every file of the revision that is not
    /// its manifest.
    fn remote_blob(&self) -> PathBuf {
        let mut blobs = Vec::new();
        collect_files(self.remote.path(), &mut blobs);
        blobs.retain(|p| {
            !p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("manifest"))
        });
        assert_eq!(blobs.len(), 1, "one output blob on the remote: {blobs:?}");
        blobs.remove(0)
    }
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read remote dir") {
        let path = entry.expect("remote entry").path();
        if path.is_dir() {
            collect_files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

fn describe(out: &Output) -> String {
    format!(
        "status: {}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Targets whose outputs meet at one path, `f` or one under it.
const CLASHING: &str = r#"
target(name = "a", driver = "bash", run = "printf a > $OUT", out = "f")
target(name = "twin", driver = "bash", run = "printf a > $OUT; true", out = "f")
target(name = "b", driver = "bash", run = "printf b > $OUT", out = "f")
target(name = "exe", driver = "bash", run = "printf a > $OUT; chmod +x $OUT", out = "f")
target(name = "link", driver = "bash", run = "printf t > t; ln -s t f", out = ["f", "t"])
target(name = "link_twin", driver = "bash", run = "printf t > t; ln -s t f; true", out = ["f", "t"])
target(name = "under", driver = "bash", run = "printf u > $OUT", out = "f/x")
target(name = "other", driver = "bash", run = "printf o > $OUT", out = "o")
target(name = "ab", driver = "group", deps = [":a", ":b"])
target(name = "a_other", driver = "group", deps = [":a", ":other"])
"#;

fn clashing() -> Ws {
    let ws = Ws::new();
    std::fs::write(ws.dir.path().join("BUILD"), CLASHING).expect("write BUILD");
    ws
}

/// When two different files have the same path, `--copy-out` would keep only the
/// one it copied last. So heph refuses before it writes anything, and names the
/// path and the selected targets.
#[test]
fn copy_out_refuses_two_files_on_one_path() {
    let ws = clashing();
    for (selection, named) in [
        ("//:ab", ["//:ab (made by //:a)", "//:ab (made by //:b)"]),
        ("//:a || //:b", ["//:a", "//:b"]),
        // The same bytes with a different exec bit, then a link and a file.
        ("//:a || //:exe", ["//:a", "//:exe"]),
        ("//:a || //:link", ["//:a", "//:link"]),
        ("//:a || //:under", ["//:a", "//:under"]),
    ] {
        let err = ws.refused(&["run", "-e", selection, "--copy-out", "out"]);
        assert!(err.contains("--copy-out"), "{selection}: {err}");
        assert!(err.contains("'f'"), "{selection}: {err}");
        for target in named {
            assert!(err.contains(target), "{selection}: {target} in {err}");
        }
        assert!(
            !ws.dir.path().join("out").exists(),
            "{selection}: nothing is written"
        );
    }
}

/// `--copy-out` accepts one file that is reached twice, and two identical files
/// on one path. It overwrites what an earlier copy left.
#[test]
fn copy_out_takes_one_file_reached_twice() {
    let ws = clashing();
    let out = ws.dir.path().join("out");
    std::fs::create_dir(&out).expect("mkdir out");
    std::fs::write(out.join("f"), "stale").expect("write stale");
    ws.run(&[
        "run",
        "-e",
        "//:a || //:twin || //:a_other",
        "--copy-out",
        "out",
    ]);
    assert_eq!(std::fs::read_to_string(out.join("f")).expect("f"), "a");
    assert_eq!(std::fs::read_to_string(out.join("o")).expect("o"), "o");

    ws.run(&[
        "run",
        "-e",
        "//:link || //:link_twin",
        "--copy-out",
        "links",
    ]);
    let link = std::fs::read_link(ws.dir.path().join("links/f")).expect("a link");
    assert_eq!(link, Path::new("t"));
}

/// A plain `heph run` on a remote hit does not open the output blob, and
/// `--cat-out` afterwards still gets the bytes the remote holds.
///
/// The remote blob is made unreadable for the plain run. Opening it fails, and
/// a failed pull makes the engine rebuild the target. The rebuild's output
/// differs from the remote's, which the engine reports as a failed run, so a
/// plain run that tried to download the blob fails. A run that did not try to
/// download it succeeds, and `--cat-out` afterwards prints the remote's bytes.
#[test]
fn plain_run_on_a_remote_hit_downloads_no_output() {
    let ws = Ws::new();
    let built = ws.run(&["run", "//:t", "--cat-out"]).stdout;
    assert!(!built.is_empty(), "the target printed its output");

    ws.drop_local_cache();
    let blob = ws.remote_blob();
    set_mode(&blob, 0o000);
    if std::fs::File::open(&blob).is_ok() {
        // Root reads through the mode bits; nothing would fail to open.
        set_mode(&blob, 0o644);
        eprintln!("skipping: an unreadable file is still readable by this user");
        return;
    }
    let plain = ws.run(&["run", "//:t"]);
    set_mode(&blob, 0o644);
    let stderr = String::from_utf8_lossy(&plain.stderr);
    assert!(
        !stderr.contains("blob download"),
        "the plain run tried to download the output: {}",
        describe(&plain)
    );

    let read = ws.run(&["run", "//:t", "--cat-out"]).stdout;
    assert_eq!(
        String::from_utf8_lossy(&read),
        String::from_utf8_lossy(&built),
        "--cat-out reads the remote's bytes, not a rebuild's"
    );
}
