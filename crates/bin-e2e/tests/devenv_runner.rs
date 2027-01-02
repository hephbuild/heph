//! Targets under a `devenv.runner`, for whole heph processes. All tests but one use
//! a stand-in for devenv.
//!
//! `crates/plugin-devenv` tests what the runner target writes. Two things need a
//! process of their own:
//!
//! - A `session` runner starts heph's own binary as the agent.
//! - The driver reads the environment of the heph process, and two users have two
//!   environments.

mod common;

use common::{BASE_CONFIG, Dist, RUN_DEADLINE, Workspace, describe};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

/// The stand-in for devenv. It gives the shell the variables that `--clean` names,
/// or all of them without that option. It adds some that devenv always sets, and
/// those of the project.
///
/// `devenv.nix` is a shell script here. `put NAME VALUE` sets a variable, and any
/// other line is a line of `enterShell`. As in devenv, a `devenv.local.nix` beside
/// it also counts, whether or not somebody declared it.
const DEVENV: &str = r#"#!/bin/sh
names=$(/usr/bin/env | sed 's/=.*//')
while [ "$1" != -- ]; do
  if [ "$1" = --clean ]; then names=$(echo "$2" | tr , ' '); fi
  shift
done
shift
put() { eval "$1=\$2"; names="$names $1"; }
put DEVENV_ROOT "$PWD"
put DEVENV_RUNTIME "$HOME/run/devenv-$$"
put SHELL "/bin/shell-of-$USER"
hash=$(printf %s "$PWD" | cksum)
put out "/nix/store/${hash%% *}-devenv-shell-env"
put outputs out
put NIX_BUILD_CORES "${hash%% *}"
put PATH /usr/bin:/bin
. ./devenv.nix
if [ -f devenv.local.nix ]; then . ./devenv.local.nix; fi
for name in $names; do
  eval "is_set=\${$name+yes} value=\${$name-}"
  if [ "$is_set" ]; then set -- "$name=$value" "$@"; fi
done
exec /usr/bin/env -i "$@"
"#;

/// Somebody with a home folder, a login shell, a devenv and a copy of the project.
///
/// The four folders are apart from each other. If one was inside another, heph could
/// miss the inner one and no test would show it.
struct User {
    name: &'static str,
    ws: Workspace,
    /// heph's home.
    heph_home: TempDir,
    /// heph's folder for temporary files.
    temp: TempDir,
}

/// heph's home has read-only folders, which `TempDir` cannot delete.
impl Drop for User {
    fn drop(&mut self) {
        common::make_writable(self.heph_home.path());
        common::make_writable(self.temp.path());
    }
}

impl User {
    /// `caches` is the end of the config.
    fn new(dist: &Dist, name: &'static str, caches: &str) -> Self {
        let ws = Workspace::new().expect("workspace");
        let plugin = dist.plugin_entry(ws.home(), "devenv").expect("plugin");
        let heph_home = tempfile::tempdir().expect("tempdir");
        let temp = tempfile::tempdir().expect("tempdir");
        let home_dir = format!("homeDir: {}\n", heph_home.path().display());
        ws.config(&format!("{BASE_CONFIG}{plugin}{home_dir}{caches}"))
            .expect("config");

        let bin = ws.home().join("bin");
        std::fs::create_dir(&bin).expect("mkdir");
        let devenv = bin.join("devenv");
        std::fs::write(&devenv, DEVENV).expect("write devenv");
        let executable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&devenv, executable).expect("chmod");
        Self {
            name,
            ws,
            heph_home,
            temp,
        }
    }

    /// The runner `//p:env` over the files that match `files`, and the target `//p:t`
    /// under it, which writes what `command` prints.
    fn targets(&self, mode: &str, files: &str, command: &str) {
        let build = format!(
            r#"
target(name = "env", driver = "devenv.runner", mode = "{mode}", deps = glob("{files}"))
target(name = "t", driver = "bash", runner = ":env", run = "({command}) > $OUT", out = "t.txt")
"#
        );
        self.write("BUILD", &build);
    }

    fn write(&self, name: &str, text: &str) {
        let path = Path::new("p").join(name);
        self.ws.write(path, text).expect("write");
    }

    fn command(&self, dist: &Dist, args: &[&str]) -> Command {
        let mut command = self.ws.cmd(dist, args);
        let bin = self.ws.home().join("bin");
        command
            .env("USER", self.name)
            .env("TMPDIR", self.temp.path())
            .env("SHELL", bin.join("sh"))
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        command
    }

    fn heph(&self, dist: &Dist, args: &[&str]) -> Output {
        let child = self
            .command(dist, args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn heph");
        common::wait_output(child, RUN_DEADLINE).expect("heph")
    }

    fn passes(&self, dist: &Dist, args: &[&str]) -> String {
        let out = self.heph(dist, args);
        assert!(out.status.success(), "{}", describe(&out));
        String::from_utf8(out.stdout).expect("text")
    }

    /// Builds `//p:t`, and returns what it wrote.
    fn built(&self, dist: &Dist) -> String {
        self.passes(dist, &["run", "//p:t", "--cat-out"])
    }
}

const DECLARED: &str = "devenv.nix";

/// Without this, the keys hold a value of the user or the machine, and nobody has a
/// cache hit from anybody else.
#[test]
fn a_second_user_gets_the_results_of_the_first_from_the_remote_cache() {
    let dist = Dist::locate();
    for mode in ["wrap", "session"] {
        let remote = tempfile::tempdir().expect("tempdir");
        let caches = format!(
            "caches:\n  shared:\n    uri: file://{}\n    read: true\n    write: true\n",
            remote.path().display()
        );
        let build = |name| {
            let user = User::new(&dist, name, &caches);
            user.write(
                "devenv.nix",
                "put APP stable\nput CACHE \"$PWD/cache\"\nput PATH \"$HOME/bin:$PATH\"",
            );
            // Two runs never print the same, so equal results are one result.
            user.targets(mode, DECLARED, "echo $APP; od -An -N8 -tx8 /dev/urandom");
            let result = user.built(&dist);
            let key = user.passes(&dist, &["inspect", "hashin", "//p:t"]);
            (key, result)
        };
        let (key, result) = build("al");
        assert!(result.starts_with("stable\n"), "{mode}: {result}");
        assert_eq!(build("robert"), (key, result), "{mode}");
    }
}

/// The runner target drops these values, and the agent has to drop the same ones.
/// Otherwise the agent refuses every session of such a project, or gives targets a
/// path of this machine that is in no key.
#[test]
fn a_session_target_gets_no_folder_of_this_user_or_machine() {
    let dist = Dist::locate();
    let al = User::new(&dist, "al", "");
    let project = format!(
        "put APP stable\nput IN_HOME {home}/x\nput IN_TEMP {temp}/x\n\
         put PATH {home}/tools:/opt/tools:$PATH",
        home = al.ws.home().display(),
        temp = al.temp.path().display(),
    );
    al.write("devenv.nix", &project);
    let command = "echo $APP,${IN_HOME-},${IN_TEMP-},; echo $PATH";
    al.targets("session", DECLARED, command);

    let result = al.built(&dist);
    let (vars, path) = result.trim().split_once('\n').expect("two lines");
    assert_eq!(vars, "stable,,,");
    let tools = path.split(':').filter(|entry| entry.ends_with("/tools"));
    assert_eq!(tools.collect::<Vec<_>>(), ["/opt/tools"], "{path}");
}

/// The output of the runner is in the keys, so it cannot hold a CA file. A target
/// under it must still get the one of its machine, and keep the key of a machine
/// without CAs.
#[test]
fn a_target_gets_the_ca_bundle_of_its_machine_and_its_key_does_not_change() {
    const EXEC: &str = "  - builtin: exec\n";
    let dist = Dist::locate();
    for mode in ["wrap", "session"] {
        let run = |name, options: &str, added_cas: &str| {
            let user = User::new(&dist, name, "");
            let config = user.ws.root().join(".hephconfig");
            let config = std::fs::read_to_string(config).expect("config");
            let config = config.replace(EXEC, &format!("{EXEC}{options}"));
            user.ws.config(&config).expect("config");
            user.write("devenv.nix", "put APP stable");
            let command = "echo $APP,${TOOL_CERT_FILE-},${SSL_CERT_FILE-}";
            user.targets(mode, DECLARED, command);
            let heph = |args: &[&str]| {
                let mut command = user.command(&dist, args);
                let out = command.env("HEPH_ADDED_CAS", added_cas).output();
                let out = out.expect("heph");
                assert!(out.status.success(), "{}", describe(&out));
                String::from_utf8(out.stdout).expect("text")
            };
            let result = heph(&["run", "//p:t", "--cat-out"]);
            let machine = user.heph_home.path().join("machine");
            let paths = result.trim().split(',').skip(1);
            let bundles: Vec<_> = paths.map(|p| Path::new(p).starts_with(&machine)).collect();
            (heph(&["inspect", "hashin", "//p:t"]), bundles, result)
        };
        let options = "    options:\n      caVariables: [TOOL_CERT_FILE]\n";
        let (key, bundles, result) = run("al", options, "on");
        assert_eq!(bundles, [true, true], "{mode}: {result}");
        let (plain_key, bundles, result) = run("robert", "", "on");
        assert_eq!(bundles, [false, true], "{mode}: {result}");
        assert_eq!(key, plain_key, "{mode}");
        let (key_without, bundles, result) = run("carla", "", "off");
        assert_eq!(bundles, [false, false], "{mode}: {result}");
        assert_eq!(key, key_without, "{mode}");
    }
}

/// A target gets the home folder only because `pass_env` names it, and only with the
/// value that is in the key.
#[test]
fn a_session_target_gets_home_only_with_the_value_that_pass_env_declared() {
    let dist = Dist::locate();
    let al = User::new(&dist, "al", "");
    al.write("devenv.nix", "put APP stable");
    al.write(
        "BUILD",
        r#"
target(name = "env", driver = "devenv.runner", mode = "session", deps = glob("devenv.nix"), pass_env = ["HOME"])
target(name = "t", driver = "bash", runner = ":env", run = "echo $HOME > $OUT", out = "t.txt")
"#,
    );

    // The refused run comes first. After a run that passes, the target is a cache
    // hit, which opens no session.
    al.write("devenv.local.nix", "put HOME /home/other");
    let out = al.heph(&dist, &["run", "//p:t"]);
    let text = describe(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("changed: HOME"), "{text}");

    std::fs::remove_file(al.ws.root().join("p/devenv.local.nix")).expect("remove");
    assert_eq!(Path::new(al.built(&dist).trim()), al.ws.home());
}

/// `enterShell` prints to the same output as the command that reads the environment.
/// Without the marks around the environment, that text becomes a part of a variable
/// or of its name, and the agent refuses the session.
///
/// This needs the real devenv, so it runs only with `HEPH_E2E_DEVENV=1`, as the tests
/// in `crates/e2e/tests/e2e/devenv_runner.rs` do.
#[test]
fn what_enter_shell_prints_is_not_in_the_environment_of_a_real_devenv() {
    if std::env::var_os("HEPH_E2E_DEVENV").is_none() {
        eprintln!("skipping: set HEPH_E2E_DEVENV=1 to run this test with the real devenv");
        return;
    }
    let dist = Dist::locate();
    // With an empty cache, nix fetches and evaluates nixpkgs again.
    let cache = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
    let cache = cache.or_else(|| Some(std::env::home_dir()?.join(".cache")));
    let cache = cache.expect("a cache folder");

    for (print, end) in [("echo", "a last newline"), ("printf", "no last newline")] {
        let ws = Workspace::new().expect("workspace");
        let plugin = dist.plugin_entry(ws.home(), "devenv").expect("plugin");
        ws.config(&format!("{BASE_CONFIG}{plugin}"))
            .expect("config");
        let project = format!(
            r#"{{ ... }}: {{
  env.APP = "from-devenv";
  enterShell = ''
    (for i in 1 2 3 4 5; do {print} PRINTED_BY_JOB=x; sleep 0.1; done) &
    {print} PRINTED_BY_SHELL=x
  '';
}}
"#
        );
        ws.write("p/devenv.nix", &project).expect("write");
        let inputs = "inputs:\n  nixpkgs:\n    url: github:cachix/devenv-nixpkgs/rolling\n";
        ws.write("p/devenv.yaml", inputs).expect("write");
        let build = ["session", "wrap"].map(|mode| {
            format!(
                r#"
target(name = "{mode}-env", driver = "devenv.runner", mode = "{mode}", deps = glob("devenv.*"))
target(name = "{mode}", driver = "bash", runner = ":{mode}-env", run = "echo $APP > $OUT", out = "{mode}.txt")
"#
            )
        });
        ws.write("p/BUILD", &build.concat()).expect("write");

        let built = |target: &str| {
            let child = ws
                .cmd(&dist, &["run", target, "--cat-out"])
                .env("XDG_CACHE_HOME", &cache)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn heph");
            let out = common::wait_output(child, RUN_DEADLINE).expect("heph");
            assert!(out.status.success(), "{target}, {end}: {}", describe(&out));
            String::from_utf8(out.stdout).expect("text")
        };
        for mode in ["session", "wrap"] {
            let result = built(&format!("//p:{mode}"));
            assert_eq!(result.trim(), "from-devenv", "{mode}, {end}");
            let runner = built(&format!("//p:{mode}-env"));
            assert!(runner.contains("APP"), "{mode}, {end}: {runner}");
            assert!(!runner.contains("PRINTED_BY"), "{mode}, {end}: {runner}");
        }
    }
}

/// A line of `enterShell` can change what a target of a session does, and set no
/// variable. If the key misses it, heph keeps a result of the old line.
#[test]
fn a_session_target_runs_again_when_a_line_that_sets_no_variable_changes() {
    let dist = Dist::locate();
    let al = User::new(&dist, "al", "");
    al.targets("session", DECLARED, "umask");
    for umask in ["0022", "0027"] {
        al.write("devenv.nix", &format!("put APP stable\numask {umask}"));
        assert_eq!(al.built(&dist).trim(), umask);
    }
}

/// Without the check, a file that nobody declared changes the results of targets,
/// and no key shows it.
#[test]
fn a_session_with_a_variable_from_an_undeclared_file_is_refused() {
    let dist = Dist::locate();
    let al = User::new(&dist, "al", "");
    al.targets("session", DECLARED, "echo $APP $LOCAL");
    al.write("devenv.nix", "put APP stable");
    al.write("devenv.local.nix", "put APP own-app\nput LOCAL own-local");

    let out = al.heph(&dist, &["run", "//p:t"]);
    let text = describe(&out);
    assert!(!out.status.success(), "{text}");
    for part in ["extra: LOCAL", "changed: APP", "`runtime_pass_env`"] {
        assert!(text.contains(part), "no {part:?} in {text}");
    }
    for value in ["own-app", "own-local"] {
        assert!(!text.contains(value), "{value:?} is in {text}");
    }

    // What the error says to do.
    al.targets("session", "devenv.*", "echo $APP $LOCAL");
    assert_eq!(al.built(&dist).trim(), "own-app own-local");
}
