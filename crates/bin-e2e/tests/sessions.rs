//! `heph session`: what a second terminal sees of a running heph.
//!
//! These tests need real processes. With a session, one heph *process* watches
//! another, and a lock wait names the holder's pid, one per process. The tests
//! also check how a process ends: its exit code, a signal, or a `SIGKILL`, which
//! no in-process test can survive. `crates/tui` and `src/commands/session` have
//! the unit tests of the recording itself.

mod common;

use common::session::{Bg, SHORT, id_in, last_end, list_entry, lock_free, sessions_dir};
use common::{Dist, Workspace, describe, signal, wait_until};

/// `exit3` is an entrypoint whose tool exits 3, and heph exits 1 for any failed
/// target. `slowok` and `slowfail` last long enough to attach to. `long` is
/// killed or interrupted before it ends. Two runs build `held` at once, and the
/// second waits on the first's result lock. The engine reports that wait only
/// after 5s, so `held` lasts longer.
const BUILD: &str = r#"
target(name = "ok", driver = "bash", run = "true", cache = False)
target(name = "fail", driver = "bash", run = "exit 1", cache = False)
target(name = "exit3", driver = "bash", entrypoint = True, run = "sleep 2; exit 3")
target(name = "slowok", driver = "bash", run = "sleep 2", cache = False)
target(name = "slowfail", driver = "bash", run = "sleep 4; exit 1", cache = False)
target(name = "long", driver = "bash", run = "sleep 60", cache = False)
target(name = "held", driver = "bash", run = "sleep 12")
"#;

fn workspace() -> Workspace {
    let ws = Workspace::new().expect("workspace");
    ws.write("pkg/BUILD", BUILD).expect("write BUILD");
    ws
}

/// The session a finished, captured run recorded.
fn session_of(ws: &Workspace, out: &std::process::Output) -> std::path::PathBuf {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let id = id_in(&stderr);
    assert!(id.is_some(), "no session announced\n{}", describe(out));
    sessions_dir(ws.home()).join(id.unwrap_or_default())
}

/// The last record is `End` with the exit code, and the lock is free, however the
/// process ends: success, a failed target, Ctrl-C, or an error before anything
/// builds. Only a `SIGKILL` leaves no `End`, and then `list` says `lost`.
#[test]
fn end_written_on_every_exit() {
    let dist = Dist::locate();
    let ws = workspace();

    for (addr, code) in [("//pkg:ok", 0), ("//pkg:fail", 1), ("//pkg:missing", 1)] {
        let out = ws.run(&dist, &["run", addr]).expect("run");
        assert_eq!(out.status.code(), Some(code), "{addr}\n{}", describe(&out));
        let dir = session_of(&ws, &out);
        let end = last_end(&dir).unwrap_or_else(|| panic!("{addr}: no End last"));
        assert_eq!(end["exit_code"], code, "{addr}: {end}");
        assert_eq!(end["panicked"], false, "{addr}: {end}");
        assert!(lock_free(&dir), "{addr}: lock still held");
    }

    // Ctrl-C: SIGINT to the process mid-target.
    let mut run = Bg::spawn(&ws, &dist, &["run", "//pkg:long"]);
    run.wait_executing("//pkg:long");
    signal(run.pid(), libc::SIGINT);
    let status = run.wait();
    let end = last_end(&run.dir)
        .unwrap_or_else(|| panic!("Ctrl-C: no End last ({status})\n{}", run.stderr()));
    assert_eq!(status.code(), Some(130), "{}", run.stderr());
    assert_eq!(end["exit_code"], 130, "{end}");
    assert!(lock_free(&run.dir), "Ctrl-C: lock still held");
    let entry = list_entry(&ws, &dist, &run.id);
    assert_eq!(entry["state"], "failed", "{entry}");

    // SIGKILL: nothing runs at exit, so there is no End. The lock is free,
    // because it ends with the process.
    let mut run = Bg::spawn(&ws, &dist, &["run", "//pkg:long"]);
    run.wait_executing("//pkg:long");
    signal(run.pid(), libc::SIGKILL);
    run.wait();
    assert!(last_end(&run.dir).is_none(), "an End after SIGKILL");
    assert!(lock_free(&run.dir), "SIGKILL: lock still held");
    let entry = list_entry(&ws, &dist, &run.id);
    assert_eq!(entry["state"], "lost", "{entry}");
}

/// Two runs build the same target: the second waits on the first's result
/// lock, and both `show` and `list --json` name the session holding it.
#[test]
fn lock_wait_names_the_holding_session() {
    let dist = Dist::locate();
    let ws = workspace();

    let mut holder = Bg::spawn(&ws, &dist, &["run", "//pkg:held"]);
    holder.wait_executing("//pkg:held");
    let mut waiter = Bg::spawn(&ws, &dist, &["run", "//pkg:held"]);

    let held_by = format!("held by session {}", holder.id);
    let mut show = String::new();
    wait_until("the waiter to name its holder", SHORT, || {
        let out = ws
            .run(&dist, &["session", "show", &waiter.id])
            .expect("session show");
        assert!(out.status.success(), "{}", describe(&out));
        show = String::from_utf8_lossy(&out.stdout).into_owned();
        show.contains(&held_by)
    });
    assert!(show.contains("Stuck on"), "{show}");
    assert!(show.contains("//pkg:held"), "{show}");

    let entry = list_entry(&ws, &dist, &waiter.id);
    let blocked = entry["blocked_on"]
        .as_array()
        .expect("blocked_on is a list");
    assert!(
        blocked.iter().any(|b| b["kind"] == "lock"
            && b["addr"] == "//pkg:held"
            && b["holder_session"] == holder.id.as_str()),
        "{entry}"
    );
    assert_eq!(entry["state"], "waiting", "{entry}");

    // The waiter's own line-backend notice names the holder's session too.
    let notice = format!("held by session {} (pid {})", holder.id, holder.pid());
    wait_until("the waiter's own notice to name its holder", SHORT, || {
        waiter.stderr().contains(&notice)
    });

    assert!(holder.wait().success(), "{}", holder.stderr());
    assert!(waiter.wait().success(), "{}", waiter.stderr());
}

/// `attach` of a session that succeeded exits 0.
#[test]
fn session_attach_mirrors_0() {
    let dist = Dist::locate();
    let ws = workspace();
    let mut run = Bg::spawn(&ws, &dist, &["run", "//pkg:slowok"]);
    let out = ws
        .run(&dist, &["session", "attach", &run.id])
        .expect("attach");
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_eq!(run.wait().code(), Some(0), "{}", run.stderr());
}

/// `attach` without a terminal prints lines and exits as the session did: 1 for a
/// failed run. heph also exits 1 for an entrypoint whose tool exits 3, so `attach`
/// exits 1 there too, and prints nothing more about the code.
#[test]
fn session_attach_mirrors_1() {
    let dist = Dist::locate();
    let ws = workspace();
    for addr in ["//pkg:slowfail", "//pkg:exit3"] {
        let mut run = Bg::spawn(&ws, &dist, &["run", addr]);
        let out = ws
            .run(&dist, &["session", "attach", &run.id])
            .expect("attach");
        assert_eq!(out.status.code(), Some(1), "{addr}: {}", describe(&out));
        assert_eq!(run.wait().code(), Some(1), "{addr}: {}", run.stderr());
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("exiting 1"),
            "a 1 mirrors as itself, no note\n{}",
            describe(&out)
        );
        assert!(
            out.stdout.is_empty(),
            "stdout not clean\n{}",
            describe(&out)
        );
    }
}

/// `attach` of a session the user cancelled exits 130, as the run did.
#[test]
fn session_attach_mirrors_130() {
    let dist = Dist::locate();
    let ws = workspace();
    let mut run = Bg::spawn(&ws, &dist, &["run", "//pkg:long"]);
    run.wait_executing("//pkg:long");
    signal(run.pid(), libc::SIGINT);
    assert_eq!(run.wait().code(), Some(130), "{}", run.stderr());
    let out = ws
        .run(&dist, &["session", "attach", &run.id])
        .expect("attach");
    assert_eq!(out.status.code(), Some(130), "{}", describe(&out));
}

/// The errors of `heph session` itself exit 1: an unknown id, and an `attach` to
/// a lost session. `inflight_round_trip` covers an `inflight` of an ended session.
#[test]
fn session_error_exits_1() {
    let dist = Dist::locate();
    let ws = workspace();

    let out = ws
        .run(&dist, &["session", "attach", "zzzzzzzzzz"])
        .expect("attach");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));

    let mut run = Bg::spawn(&ws, &dist, &["run", "//pkg:long"]);
    run.wait_executing("//pkg:long");
    signal(run.pid(), libc::SIGKILL);
    run.wait();
    let out = ws
        .run(&dist, &["session", "attach", &run.id])
        .expect("attach");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("was lost"),
        "{}",
        describe(&out)
    );
}

/// `inflight` gets the in-flight report of a live run through the session
/// directory, without a signal. The run continues and exits with its own code. An
/// ended session cannot answer, so `inflight` exits 1.
#[test]
fn inflight_round_trip() {
    let dist = Dist::locate();
    let ws = workspace();

    let mut run = Bg::spawn(&ws, &dist, &["run", "//pkg:slowfail"]);
    run.wait_executing("//pkg:slowfail");
    let out = ws
        .run(&dist, &["session", "inflight", &run.id])
        .expect("inflight");
    assert!(out.status.success(), "{}", describe(&out));
    let report = String::from_utf8_lossy(&out.stdout);
    let written = std::fs::read_to_string(run.dir.join("inflight.txt")).expect("inflight.txt");
    assert!(!written.trim().is_empty(), "an empty report");
    assert_eq!(report.trim_end(), written.trim_end());
    assert!(
        !run.dir.join("inflight.request").exists(),
        "the request was not consumed"
    );
    // The failed build's own code, recorded as such.
    assert_eq!(run.wait().code(), Some(1), "{}", run.stderr());
    assert_eq!(last_end(&run.dir).expect("an End")["exit_code"], 1);

    let out = ws
        .run(&dist, &["session", "inflight", &run.id])
        .expect("inflight");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
}

/// `HEPH_NO_SESSION=1`: no directory, no start line.
#[test]
fn no_session_env() {
    let dist = Dist::locate();
    let ws = workspace();

    let out = ws
        .cmd(&dist, &["run", "//pkg:ok"])
        .env("HEPH_NO_SESSION", "1")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run");
    assert!(out.status.success(), "{}", describe(&out));
    assert!(
        id_in(&String::from_utf8_lossy(&out.stderr)).is_none(),
        "{}",
        describe(&out)
    );
    let sessions = sessions_dir(ws.home());
    assert!(
        std::fs::read_dir(&sessions).map_or(true, |mut d| d.next().is_none()),
        "a session was recorded under {}",
        sessions.display()
    );

    // The control: the same run without the variable does record a session.
    let out = ws.run(&dist, &["run", "//pkg:ok"]).expect("run");
    assert!(out.status.success(), "{}", describe(&out));
    assert!(last_end(&session_of(&ws, &out)).is_some());
}

/// The shipped binary records where it ran: `meta.json` holds the workspace root
/// and the directory heph was started in. Inside a workspace, `list` shows the
/// sessions of that workspace. `list --all` shows every session under the same
/// `HOME`.
#[test]
fn list_filters_by_workspace() {
    let dist = Dist::locate();
    let a = workspace();
    let b = workspace();
    // One `HOME` for both, so both sessions land in one sessions directory.
    let home = a.home();
    let run_in = |ws: &Workspace, cwd: &std::path::Path, args: &[&str]| {
        let child = ws
            .cmd(&dist, args)
            .current_dir(cwd)
            .env("HEPH_CWD", cwd)
            .env("HOME", home)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn");
        common::wait_output(child, common::RUN_DEADLINE).expect("run")
    };
    let canonical = |p: &std::path::Path| std::fs::canonicalize(p).expect("canonicalize");

    // Started in a package directory, so `cwd` and the root differ.
    let mut ids = Vec::new();
    for ws in [&a, &b] {
        let cwd = ws.root().join("pkg");
        let out = run_in(ws, &cwd, &["run", "//pkg:ok"]);
        assert!(out.status.success(), "{}", describe(&out));
        let id = id_in(&String::from_utf8_lossy(&out.stderr));
        assert!(id.is_some(), "no session announced\n{}", describe(&out));
        let id = id.unwrap_or_default();
        let meta: serde_json::Value = serde_json::from_slice(
            &std::fs::read(sessions_dir(home).join(&id).join("meta.json")).expect("meta.json"),
        )
        .expect("meta.json parses");
        for (field, want) in [("workspace_root", ws.root()), ("cwd", cwd.as_path())] {
            let got = meta[field].as_str();
            assert!(got.is_some(), "{field} recorded: {meta}");
            assert_eq!(
                canonical(std::path::Path::new(got.unwrap_or_default())),
                canonical(want),
                "{field}: {meta}"
            );
        }
        ids.push(id);
    }

    let listed = |all: bool| -> Vec<String> {
        let mut args = vec!["session", "list", "--json"];
        if all {
            args.push("--all");
        }
        let out = run_in(&a, a.root(), &args);
        assert!(out.status.success(), "{}", describe(&out));
        let list: serde_json::Value = serde_json::from_slice(&out.stdout).expect("list --json");
        let mut ids: Vec<String> = list
            .as_array()
            .unwrap_or_else(|| panic!("list --json is a bare array: {list}"))
            .iter()
            .filter_map(|s| s["id"].as_str().map(str::to_owned))
            .collect();
        ids.sort();
        ids
    };
    let [in_a, in_b]: [String; 2] = ids.try_into().expect("two sessions");
    assert_eq!(listed(false), vec![in_a.clone()], "only this workspace's");
    let mut both = vec![in_a, in_b];
    both.sort();
    assert_eq!(listed(true), both, "--all lists every workspace's");

    // The temp `HOME` has no `.hephconfig` above it, so it is outside a
    // workspace. There `list` shows every session and says so. It says it on
    // stderr only, so the stdout of `--json` still parses as one document.
    let out = run_in(&a, home, &["session", "list", "--json"]);
    assert!(out.status.success(), "{}", describe(&out));
    const NOTE: &str = "heph: not in a workspace; listing the sessions of every workspace";
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains(NOTE),
        "the note leaked onto stdout\n{}",
        describe(&out)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(NOTE),
        "no scope note on stderr\n{}",
        describe(&out)
    );
    let list: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("stdout is not JSON: {e}\n{}", describe(&out)));
    let mut widened: Vec<String> = list
        .as_array()
        .unwrap_or_else(|| panic!("list --json is a bare array: {list}"))
        .iter()
        .filter_map(|s| s["id"].as_str().map(str::to_owned))
        .collect();
    widened.sort();
    assert_eq!(widened, both, "outside a workspace lists every workspace's");
}

/// `run --raw` sets up no session: there is no directory, and stderr holds only
/// the tool's bytes. It has no start line and no "records no session" warning.
#[test]
fn raw_records_no_session() {
    let dist = Dist::locate();
    let ws = workspace();
    ws.write(
        "raw/BUILD",
        r#"target(name = "tool", driver = "bash", entrypoint = True, run = "echo raw-tool-bytes")"#,
    )
    .expect("write BUILD");

    let out = ws
        .cmd(&dist, &["run", "//raw:tool", "--raw"])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run");
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "raw-tool-bytes\n",
        "{}",
        describe(&out)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "",
        "{}",
        describe(&out)
    );
    let sessions = sessions_dir(ws.home());
    assert!(
        std::fs::read_dir(&sessions).map_or(true, |mut d| d.next().is_none()),
        "a session was recorded under {}",
        sessions.display()
    );
}

/// What a target asked to approve can be read after the run is over, from another
/// process: here a run without a terminal, which refuses, then one with
/// `--auto-approve`. The notice's source is gone by then, so the text can only
/// come from the session.
#[test]
fn session_approvals_after_exit() {
    let dist = Dist::locate();
    let ws = workspace();
    ws.write("gate/PLAN", "drop the table\n")
        .expect("write PLAN");
    ws.write(
        "gate/BUILD",
        r#"
target(
    name = "apply",
    driver = "bash",
    deps = {"plan": "//@heph/fs:file@f=gate/PLAN"},
    approval = {"required": True, "notice": ["plan"]},
    run = "true",
    cache = False,
)
"#,
    )
    .expect("write BUILD");
    let refused = ws.run(&dist, &["run", "//gate:apply"]).expect("run");
    assert_eq!(refused.status.code(), Some(1), "{}", describe(&refused));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("requires approval"),
        "the run fails for lack of an approval: {}",
        describe(&refused)
    );
    let approved = ws
        .run(&dist, &["run", "--auto-approve", "//gate:apply"])
        .expect("run");
    assert_eq!(approved.status.code(), Some(0), "{}", describe(&approved));
    std::fs::remove_file(ws.root().join("gate/PLAN")).expect("remove PLAN");

    for (out, outcome) in [(&refused, "✗ rejected"), (&approved, "✓ approved")] {
        let dir = session_of(&ws, out);
        let id = dir.file_name().expect("id").to_string_lossy().into_owned();
        let read = ws
            .run(&dist, &["session", "approvals", &id, "//gate:apply"])
            .expect("approvals");
        assert_eq!(read.status.code(), Some(0), "{}", describe(&read));
        let text = String::from_utf8_lossy(&read.stdout);
        assert!(text.contains(outcome), "{text}");
        assert!(text.contains("drop the table"), "{text}");
    }
}
