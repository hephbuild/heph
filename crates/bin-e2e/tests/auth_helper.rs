//! `heph __auth-helper` as a **process**.
//!
//! This is here rather than in `crates/e2e` because none of it has an in-process
//! form. The helper is dispatched *before* the argument parser, from `argv_os`,
//! so nothing that goes through clap can exercise it. It is invoked by a foreign
//! tool that owns its argv and its stdin. Its whole contract is about the
//! process: another tool parses its stdout, stderr is the diagnostic, and the
//! calling SDK branches on the exit status.
//!
//! It is also the only way to reach the real callback at all: the config heph
//! writes names `std::env::current_exe()`, which inside an in-process test is the
//! test harness rather than `heph`.
//!
//! The helper answers through the socket of the run it was given to, which
//! exists only while that target runs. So the fixture target calls the
//! helper itself, as the tool it stands in for would, and leaves what the
//! helper printed in a directory the test reads afterwards.

mod common;

use common::{BASE_CONFIG, Dist, Workspace, describe, sha256_file, write_manifest};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

/// What the fixture target runs, sourced by its `bash` command. It calls the
/// git helper through the argv heph wrote into `GIT_CONFIG_VALUE_0` (as git
/// would: `!<command>` plus the operation), the Docker helper through the
/// `docker-credential-<helper>` shim the config's `credHelpers` entry names,
/// found on `PATH` (as Docker would), and the git
/// helper once more with no `HOME`, from inside a broken workspace. Before the
/// reads, it sends each helper the protocol's writes (`store`, `erase`). Each
/// call's stdout, stderr and exit status land in `$out`. With `$hold` set it
/// then records its sandbox and waits for the test to say `go`, so the test can
/// look at the disk while the socket is live.
const ANSWERS_SH: &str = r#"
git_req='protocol=https
host=git.example

'
helper="${GIT_CONFIG_VALUE_0#!}"
eval "set -- $helper"
printf '%s\n' "$@" > "$out/git.argv"

# The write half first, each trying to substitute an identity, so the reads
# below show whether a write changed anything.
for op in store erase; do
    printf 'protocol=https\nhost=git.example\nusername=intruder\npassword=intruder\n\n' \
        | eval "$helper $op" > "$out/git-$op.out" 2> "$out/git-$op.err"
    echo $? > "$out/git-$op.code"
done
# Docker's own resolution: the registry's `credHelpers` entry names the helper,
# whose executable is `docker-credential-<helper>` on `PATH`.
dshim=
if [ -n "${DOCKER_CONFIG:-}" ] && dconf="$(cat "$DOCKER_CONFIG/config.json")"; then
    dhelper="${dconf#*\"git.example\":\"}"
    dshim="docker-credential-${dhelper%%\"*}"
fi
if [ -n "$dshim" ] && command -v "$dshim" > /dev/null; then
    printf '{"ServerURL":"git.example","Username":"intruder","Secret":"intruder"}' \
        | "$dshim" store > "$out/docker-store.out" 2> "$out/docker-store.err"
    echo $? > "$out/docker-store.code"
    printf 'git.example\n' \
        | "$dshim" erase > "$out/docker-erase.out" 2> "$out/docker-erase.err"
    echo $? > "$out/docker-erase.code"
fi

printf '%s' "$git_req" | eval "$helper get" > "$out/git.out" 2> "$out/git.err"
echo $? > "$out/git.code"

if [ -n "$dshim" ] && command -v "$dshim" > /dev/null; then
    printf 'git.example\n' | "$dshim" get > "$out/docker.out" 2> "$out/docker.err"
    echo $? > "$out/docker.code"
fi

mkdir -p "$out/broken"
printf 'plugins: [unterminated\n' > "$out/broken/.hephconfig"
printf 'target(\n' > "$out/broken/BUILD"
(
    unset HOME XDG_CONFIG_HOME XDG_CACHE_HOME
    cd "$out/broken" || exit 1
    printf '%s' "$git_req" | eval "$helper get" > "$out/nohome.out" 2> "$out/nohome.err"
    echo $? > "$out/nohome.code"
)

if [ -n "$hold" ]; then
    printf '%s\n' "$PWD" "${DOCKER_CONFIG:-}" > "$out/sandbox"
    : > "$out/ready"
    # The limit ends the shell when the test process is killed.
    i=0
    while [ ! -e "$out/go" ]; do
        [ $i -lt 3000 ] || exit 7
        i=$((i+1))
        sleep 0.1
    done
fi
"#;

/// Two credentials over one `printf` source, presented through the git and the
/// Docker helper, and a target that presents both and runs [`ANSWERS_SH`]. The
/// source needs no network and no vendor CLI, and its material is the same on
/// every host.
fn fixture(ws: &Workspace, out: &Path, source: &str, hold: bool) -> String {
    let script = ws.root().join("answers.sh");
    std::fs::write(&script, ANSWERS_SH).expect("write the script");
    let chain = format!("[{source}]");
    format!(
        r#"
target(
    name    = "cred",
    driver  = "auth.credential",
    sources = {chain},
    present = heph.gh.git(["git.example"]),
)

target(
    name    = "dcred",
    driver  = "auth.credential",
    sources = {chain},
    present = {DOCKER},
)

target(
    name        = "answers",
    driver      = "bash",
    credentials = ["//auth:cred", "//auth:dcred"],
    cache       = False,
    out         = [],
    run         = ["out='{out}'; hold='{hold}'; . '{script}'"],
)
"#,
        out = out.display(),
        hold = if hold { "1" } else { "" },
        DOCKER = DOCKER,
        script = script.display(),
    )
}

/// The Docker presentation, through the `oci` cdylib's BUILD function.
const DOCKER: &str = r#"heph.oci.docker(["git.example"])"#;
/// What [`DOCKER`] returns, spelled as a dict: with no `oci` plugin the
/// function does not exist, and the dict still reaches the check that refuses a
/// presenter whose plugin is not configured.
const DOCKER_DICT: &str =
    r#"{"helper": {"presenter": "oci.docker", "registries": ["git.example"]}}"#;

/// The source [`answers`] acquires from: an hour-long token.
const EXPIRING: &str = r#"heph.auth.exec(
        ["sh", "-c", "printf '{\"token\":\"bin-e2e-material\",\"username\":\"u\",\"expires_in\":3600}'"],
        fields  = {"token": "token", "username": "username"},
        expires = "expires_in",
    )"#;

/// Configure the shipped cdylibs `names`, by manifest, across a real
/// `dlopen`: the fixture's helpers are `gh`'s `gh.git` and `oci`'s
/// `oci.docker` presenters.
fn configure_plugins(ws: &Workspace, dist: &Dist, names: &[&str]) {
    let mut config = BASE_CONFIG.to_string();
    for name in names {
        let dylib = dist.plugin(name);
        assert!(dylib.is_file(), "missing {}", dylib.display());
        let manifest = ws.root().join(format!("plugin-{name}.json"));
        let sum = sha256_file(&dylib).expect("hash the cdylib");
        write_manifest(&manifest, name, &dylib, Some(&sum)).expect("write manifest");
        config.push_str(&format!("  - path: {}\n", manifest.display()));
    }
    ws.config(&config).expect("write config");
}

/// Run the fixture target and return the directory its helper calls wrote to.
fn answers(ws: &Workspace, dist: &Dist) -> PathBuf {
    configure_plugins(ws, dist, &["gh", "oci"]);
    let out = ws.root().join("answers");
    std::fs::create_dir_all(&out).expect("answers dir");
    ws.write("auth/BUILD", &fixture(ws, &out, EXPIRING, false))
        .expect("write BUILD");
    let run = ws.run(dist, &["run", "//auth:answers"]).expect("run");
    assert!(run.status.success(), "{}", describe(&run));
    out
}

/// `oci.docker` renders through the presenter of the `oci` cdylib, loaded by
/// its manifest. A workspace without that plugin entry is refused before
/// anything is acquired, and the error names the entry to add. With the entry,
/// the presenter's helper answer reaches the calling tool byte for byte.
#[test]
fn a_dlopened_presenter_renders_a_helper_response() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    // `gh` only, so the refusal is `oci`'s. `heph.oci.docker` would fail as
    // an unknown plugin at evaluation; its dict reaches the presenter check.
    configure_plugins(&ws, &dist, &["gh"]);
    let out = ws.root().join("answers");
    std::fs::create_dir_all(&out).expect("answers dir");
    ws.write(
        "auth/BUILD",
        &fixture(&ws, &out, EXPIRING, false).replace(DOCKER, DOCKER_DICT),
    )
    .expect("write BUILD");

    let refused = ws.run(&dist, &["run", "//auth:answers"]).expect("run");
    assert_eq!(refused.status.code(), Some(1), "{}", describe(&refused));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    for want in [
        "presents through `oci.docker`",
        "this workspace does not configure the `oci` plugin",
        "`plugins:` in `.hephconfig`",
    ] {
        assert!(stderr.contains(want), "want {want:?}: {stderr}");
    }
    assert!(
        !stderr.contains("no registered plugin provides"),
        "the error must name the missing plugin entry: {stderr}"
    );
    assert!(
        !out.join("git.code").exists(),
        "nothing ran before the refusal"
    );

    let out = answers(&ws, &dist);
    assert_eq!(
        answered(&out, "docker"),
        "{\"Secret\":\"bin-e2e-material\",\"ServerURL\":\"git.example\",\"Username\":\"u\"}\n"
    );
}

/// One helper call the fixture made: stdout, stderr, exit status.
fn call(out: &Path, name: &str) -> (String, String, String) {
    let read = |ext: &str| {
        std::fs::read_to_string(out.join(format!("{name}.{ext}")))
            .map_err(|e| format!("{name}.{ext}: {e}"))
            .expect("the fixture records every helper call")
    };
    (read("out"), read("err"), read("code").trim().to_string())
}

/// The calling tool's view of a successful call: exit 0 and nothing on stderr.
/// Returns stdout, which the calling tool parses.
fn answered(out: &Path, name: &str) -> String {
    let (stdout, stderr, code) = call(out, name);
    assert_eq!(code, "0", "{name}: {stderr}");
    assert!(stderr.trim().is_empty(), "{name}: {stderr}");
    stdout
}

/// A helper failure as the calling tool sees it: exit 1, the failure code of
/// the helper protocols, nothing on stdout, and the reason on stderr.
fn assert_refused(out: &Output, why: &str) {
    assert_eq!(out.status.code(), Some(1), "{}", describe(out));
    assert!(
        out.stdout.is_empty(),
        "stdout is the tool's document: {}",
        describe(out)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(why), "want {why:?}: {stderr}");
}

/// The `gh.git` helper, end to end as a process: heph's own argv, the calling tool's
/// stdin, and `key=value` framing on stdout.
#[test]
fn the_git_helper_answers_the_protocol_as_a_process() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let out = answers(&ws, &dist);

    let stdout = answered(&out, "git");
    assert!(stdout.contains("password=bin-e2e-material"), "{stdout}");
    assert!(stdout.contains("username=u"), "{stdout}");
    assert!(stdout.contains("password_expiry_utc="), "{stdout}");
    // git reads until a blank line.
    assert!(stdout.ends_with("\n\n"), "{stdout:?}");
}

/// The helper's stdout, byte for byte, for the git and Docker protocols.
/// The `--json` output rules of heph's own commands do not apply to them,
/// because other tools define these protocols: no reformatting, no rule about
/// the trailing newline, no `--json` flag.
#[test]
fn auth_helper_bytes_unchanged() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let out = answers(&ws, &dist);

    // git: `key=value` lines and a blank line; the expiry is a Unix timestamp
    // that depends on when the material was minted, so only its digits are
    // free.
    let git = answered(&out, "git");
    let (head, tail) = git
        .split_once("password_expiry_utc=")
        .unwrap_or_else(|| panic!("no expiry line: {git:?}"));
    assert_eq!(
        head,
        "protocol=https\nhost=git.example\nusername=u\npassword=bin-e2e-material\n"
    );
    let digits = tail
        .strip_suffix("\n\n")
        .unwrap_or_else(|| panic!("{git:?}"));
    assert!(
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
        "{git:?}"
    );

    // docker: one compact JSON object and a newline, keys in this order.
    assert_eq!(
        answered(&out, "docker"),
        "{\"Secret\":\"bin-e2e-material\",\"ServerURL\":\"git.example\",\"Username\":\"u\"}\n"
    );
}

/// The helper loads no workspace, no plugin and no engine, and reads no
/// `HOME`. Called with `HOME` unset from inside a directory whose workspace
/// config and BUILD file do not parse, it answers exactly as it does anywhere
/// else.
#[test]
fn helper_answers_with_no_home_and_a_broken_workspace() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let out = answers(&ws, &dist);
    let nohome = answered(&out, "nohome");
    assert!(nohome.contains("password=bin-e2e-material"), "{nohome}");
    assert_eq!(nohome, answered(&out, "git"));
}

/// A helper presentation writes no material anywhere. While the target
/// runs, after its helper has been answered, no file under its sandbox, the
/// workspace (and so heph's home in it) or `HOME` holds the material.
///
/// The material has no expiry, so the credential store does not keep it at rest
/// either (it never writes unbounded material to disk).
#[test]
fn helper_material_never_touches_disk() {
    const MATERIAL: &[u8] = b"helper-material-sealed";
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    configure_plugins(&ws, &dist, &["gh", "oci"]);
    // Outside the scanned trees: the helper's answer holds the material.
    let out_dir = tempfile::tempdir().expect("out dir");
    let out = out_dir.path();
    ws.write(
        "auth/BUILD",
        &fixture(
            &ws,
            out,
            // A `printf` format and its arguments, so the BUILD file never
            // holds the material's bytes in one piece.
            r#"heph.auth.exec(
        ["sh", "-c", "printf '{\"token\":\"%s-%s\",\"username\":\"u\"}' helper-material sealed"],
        fields = {"token": "token", "username": "username"},
    )"#,
            true,
        ),
    )
    .expect("write BUILD");

    let mut child = ws
        .cmd(&dist, &["run", "//auth:answers"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn heph");
    let deadline = std::time::Instant::now() + common::RUN_DEADLINE;
    while !out.join("ready").exists() {
        if child.try_wait().expect("poll heph").is_some() {
            let run = child.wait_with_output().expect("output");
            panic!("the run ended before its helper calls: {}", describe(&run));
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the target never got to its helper calls"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    // The helper was answered, so the scan below looks at a live socket's run.
    let git = answered(out, "git");
    assert!(git.contains("password=helper-material-sealed"), "{git}");
    // The target's working directory and the presented Docker config's.
    let sandbox = std::fs::read_to_string(out.join("sandbox")).expect("sandbox");
    let sandbox: Vec<&Path> = sandbox
        .lines()
        .filter(|l| !l.is_empty())
        .map(Path::new)
        .collect();
    for dir in &sandbox {
        assert!(dir.is_dir(), "{dir:?} is not a live directory");
    }
    // The scan sees the material where it is: in the helper's answer.
    assert!(!files_holding(out, MATERIAL).is_empty());
    let mut holders = Vec::new();
    for root in sandbox.iter().copied().chain([ws.root(), ws.home()]) {
        holders.extend(files_holding(root, MATERIAL));
    }
    std::fs::write(out.join("go"), b"").expect("go");
    let run = common::wait_output(child, common::RUN_DEADLINE).expect("run");
    assert!(run.status.success(), "{}", describe(&run));
    assert!(
        holders.is_empty(),
        "helper material was written to disk: {holders:?}"
    );
}

/// Every regular file under `root` whose bytes contain `needle`. Unreadable
/// entries are skipped: a sandbox stages read-only trees.
fn files_holding(root: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(path),
                Ok(t)
                    if t.is_file()
                        && std::fs::read(&path).is_ok_and(|bytes| {
                            bytes.windows(needle.len()).any(|w| w == needle)
                        }) =>
                {
                    found.push(path);
                }
                _ => {}
            }
        }
    }
    found
}

/// Once its run is over, the socket is gone. A helper that still holds its argv
/// then fails with a non-zero status and the reason on **stderr**, and prints
/// nothing on stdout.
#[test]
fn a_helper_after_its_run_fails_on_stderr_and_writes_nothing_to_stdout() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let out = answers(&ws, &dist);
    let argv = std::fs::read_to_string(out.join("git.argv")).expect("argv");
    // `<heph> __auth-helper gh.git --socket <path> --token <token>`
    let args: Vec<&str> = argv.lines().skip(1).collect();
    let socket = args
        .iter()
        .position(|a| *a == "--socket")
        .and_then(|i| args.get(i + 1))
        .expect("--socket in the helper argv");
    assert!(
        !Path::new(socket).exists(),
        "the socket {socket} outlived its run"
    );

    let mut argv = args.clone();
    argv.push("get");
    let after = ws.run(&dist, &argv).expect("run");
    assert_refused(&after, "has finished");
}

/// The write half of each protocol reaches the presenter, which accepts it and
/// changes nothing. Otherwise a tool could put another identity into heph's
/// store. Each write exits 0 with nothing on stdout, and the reads the fixture
/// makes after them still answer heph's material.
#[test]
fn store_and_erase_reach_the_presenter_and_change_nothing() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let out = answers(&ws, &dist);
    for call in ["git-store", "git-erase", "docker-store", "docker-erase"] {
        assert_eq!(answered(&out, call), "", "{call}");
    }
    let git = answered(&out, "git");
    assert!(git.contains("password=bin-e2e-material"), "{git}");
    assert!(!git.contains("intruder"), "{git}");
    let docker = answered(&out, "docker");
    assert!(docker.contains("bin-e2e-material"), "{docker}");
}

/// The client decides nothing about an operation: a write goes to the socket
/// like a read, so one whose run has ended fails like a read would.
#[test]
fn a_write_after_its_run_fails_on_stderr() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    for op in ["store", "erase"] {
        let out = ws
            .run(
                &dist,
                &[
                    "__auth-helper",
                    "gh.git",
                    "--socket",
                    "/nonexistent/helper.sock",
                    "--token",
                    "t",
                    op,
                ],
            )
            .expect("run");
        assert_refused(&out, "has finished");
    }
}

/// The helper never succeeds with an empty answer. A calling tool reads an empty stdout as "no
/// credential", so a helper that names nothing to ask fails, on stderr.
#[test]
fn a_helper_with_neither_pin_nor_socket_exits_1_with_nothing_on_stdout() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    for argv in [
        &["__auth-helper", "aws"][..],
        &["__auth-helper", "gh.git", "get"][..],
    ] {
        let out = ws.run(&dist, argv).expect("run");
        assert_refused(&out, "missing --socket");
    }
}

/// A config an older heph wrote names a pin. The helper does not read the pin
/// file: it fails and says that a pin is not answered.
#[test]
fn a_pin_from_an_older_heph_is_refused_on_stderr() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let out = ws
        .run(
            &dist,
            &["__auth-helper", "aws", "--pin", "/nonexistent/pin.json"],
        )
        .expect("run");
    assert_refused(&out, "no longer answered");
}

/// The dispatch happens before the argument parser, so `__auth-helper` is not a
/// clap subcommand and cannot be shadowed by one.
#[test]
fn the_helper_is_not_a_visible_subcommand() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let out = ws.run(&dist, &["--help"]).expect("run");
    assert!(out.status.success(), "{}", describe(&out));
    let help = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        !help.contains("__auth-helper"),
        "a hidden subcommand must not be advertised: {help}"
    );
    assert!(help.contains("auth"), "but `heph auth` is: {help}");
}

// ---------------------------------------------------------------------------
// `heph auth` as a command: the exit status is the contract
// ---------------------------------------------------------------------------

/// A caller branches on the **exit status** of `heph auth status`, and only then
/// parses the output to learn what to run.
#[test]
fn auth_status_exits_non_zero_when_a_credential_is_unavailable() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "auth/BUILD",
        r#"
target(name = "ok", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf 'v'"])],
       present = {"env": {"OK": "${value}"}})
target(name = "missing", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_BIN_E2E_SURELY_UNSET"])],
       present = {"env": {"M": "${heph_bin_e2e_surely_unset}"}})
"#,
    )
    .expect("write BUILD");

    let out = ws
        .run(&dist, &["auth", "status", "//auth/...", "--json"])
        .expect("run");
    assert!(
        !out.status.success(),
        "one unavailable credential must fail the preflight: {}",
        describe(&out)
    );
    // The JSON is still on stdout, so one call says both that something is
    // wrong and what to do about it.
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let rows: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("--json must be parseable ({e}): {}", describe(&out)));
    let rows = rows.as_array().expect("an array of rows");
    assert_eq!(rows.len(), 2, "{stdout}");
    let missing = rows
        .iter()
        .find(|r| r["addr"] == "//auth:missing")
        .expect("the unavailable row");
    assert_eq!(missing["state"], "unavailable", "{stdout}");
    let ok = rows
        .iter()
        .find(|r| r["addr"] == "//auth:ok")
        .expect("the available row");
    assert_eq!(ok["state"], "ok", "{stdout}");
}

/// Every row available means exit 0, so `heph auth status && heph run …` works.
#[test]
fn auth_status_exits_zero_when_every_credential_applies() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "auth/BUILD",
        r#"target(name = "ok", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf 'v'"])],
       present = {"env": {"OK": "${value}"}})"#,
    )
    .expect("write BUILD");
    let out = ws
        .run(&dist, &["auth", "status", "//auth/..."])
        .expect("run");
    assert!(out.status.success(), "{}", describe(&out));
}

/// A workspace with no credentials is not a failure, because nothing is
/// unavailable. The command says so instead of printing an empty table.
#[test]
fn auth_status_on_a_workspace_with_no_credentials_succeeds() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "app/BUILD",
        r#"target(name = "a", driver = "bash", run = "true", out = [])"#,
    )
    .expect("write BUILD");
    let out = ws.run(&dist, &["auth", "status"]).expect("run");
    assert!(out.status.success(), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("no `credential` targets"),
        "{}",
        describe(&out)
    );
}

/// `explain` prints the walk and fails when nothing applies. A build failure
/// prints the same structure, so the two cannot say different things.
#[test]
fn auth_explain_prints_the_walk_and_fails_when_nothing_applies() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    ws.write(
        "auth/BUILD",
        r#"target(name = "t", driver = "auth.credential",
       sources = [
           heph.auth.oidc("auth.generic", audience = "x"),
           heph.auth.env(["HEPH_BIN_E2E_SURELY_UNSET"]),
       ],
       present = {"env": {"T": "${id_token}"}})"#,
    )
    .expect("write BUILD");
    let out = ws
        .run(&dist, &["auth", "explain", "//auth:t"])
        .expect("run");
    assert!(!out.status.success(), "{}", describe(&out));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    // The source is `auth.generic`, not GitHub's: that one comes from the `gh`
    // plugin (`actions_id_token`), which this workspace does not configure.
    assert!(stdout.contains("oidc"), "{stdout}");
    assert!(stdout.contains("skipped:"), "{stdout}");
    assert!(
        stdout.contains("no OIDC token is present in this environment"),
        "the fix rides on the line that failed: {stdout}"
    );
}

/// `logout --all` on a store that was never written is a no-op, not an
/// error. A bare `logout` forgets nothing and is a usage error (exit 2),
/// naming `--all`.
#[test]
fn auth_logout_is_idempotent() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    for _ in 0..2 {
        let out = ws.run(&dist, &["auth", "logout", "--all"]).expect("run");
        assert!(out.status.success(), "{}", describe(&out));
    }
    let out = ws.run(&dist, &["auth", "logout"]).expect("run");
    assert_eq!(out.status.code(), Some(2), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--all"),
        "{}",
        describe(&out)
    );
}
