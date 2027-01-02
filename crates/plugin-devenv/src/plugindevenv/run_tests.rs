//! Whole runs under a heph that has the feature `runner_json.recorded_env`, with a
//! stand-in for devenv.

use super::log_tests::{run_with_cas, script, try_parse};
use super::*;
use hcore::hasync::StdCancellationToken;
use hcore::htvalue::Value;
use std::sync::Mutex;

/// The stand-in for devenv. It gives the shell the variables that `--clean` names,
/// those that devenv always sets, and those that `devenv.nix` sets. That file is a
/// shell script here, and calls `put NAME VALUE`. What it prints comes before the
/// output of the command, as with `enterShell`.
const DEVENV: &str = r#"printf '%s\n' "$@" > "$0.args"
: > "$0.vars"
put() { printf '%s=%s\0' "$1" "$2" >> "$0.vars"; }
while [ "$1" != --clean ]; do shift; done
old=$IFS; IFS=,
for name in $2; do
  eval "is_set=\${$name+yes} value=\${$name-}"
  if [ "$is_set" ]; then put "$name" "$value"; fi
done
IFS=$old
put SHELL "/bin/shell-of-$USER"
put DEVENV_ROOT "$PWD"
put DEVENV_STATE "$PWD/.devenv/state"
put DEVENV_RUNTIME "$HOME/run/devenv-$$"
put PATH "/usr/bin:/bin"
put NIX_CFLAGS_COMPILE "-O2 -frandom-seed=$$"
put shellHook "source $PWD/.devenv/load"
hash=$(printf %s "$PWD" | cksum)
put out "/nix/store/${hash%% *}-devenv-shell-env"
put outputs "out ${hash%% *}"
put NIX_BUILD_CORES "${hash%% *}"
. ./devenv.nix
while [ "$1" != -- ]; do shift; done
shift
VARS=$0.vars PATH=$0.shell:/usr/bin:/bin exec "$@""#;

/// What every machine has at the same path: devenv, and no nix.
struct Tools(tempfile::TempDir);

impl Tools {
    fn new() -> Self {
        let tools = Self(tempfile::tempdir().expect("tempdir"));
        tools.devenv(DEVENV);
        // The `env` of the shell. It has the variables of the stand-in, and not
        // those that this process gave to the stand-in.
        script(&tools.0.path().join("devenv.shell/env"), "cat \"$VARS\"");
        tools
    }

    fn devenv(&self, body: &str) {
        script(&self.0.path().join("devenv"), body);
    }

    /// The arguments of the last devenv command.
    fn args(&self) -> Vec<String> {
        let args = std::fs::read_to_string(self.0.path().join("devenv.args"));
        let args = args.expect("devenv ran");
        args.lines().map(ToOwned::to_owned).collect()
    }
}

/// Somebody who builds the project on a machine of their own.
struct User {
    dir: tempfile::TempDir,
    driver: Driver,
    /// The CA bundle that heph gives each run.
    ca_bundle: Option<PathBuf>,
}

impl User {
    /// heph has the bundle `ca` of the machine, if it has added CAs. `env` is what
    /// heph's environment has more than the variables of a login.
    fn new(tools: &Tools, name: &str, ca: Option<&str>, env: &[(&str, &str)]) -> Self {
        let dir = tempfile::Builder::new().prefix(name).tempdir();
        let dir = dir.expect("tempdir");
        let at = |name: &str| dir.path().join(name).display().to_string();
        let mut driver = Driver::new(&dir.path().join("heph/plugin"));
        driver.devenv_bin = tools.0.path().join("devenv").display().to_string();
        driver.home = Some(dir.path().join("home"));
        driver.temp = dir.path().join("tmp");
        driver.store_dir = "/no-store".to_string();
        let login = [
            ("HOME", at("home")),
            ("USER", name.to_string()),
            ("SHELL", at("home/bin/sh")),
            ("PATH", format!("{}:/usr/bin:/bin", at("home/bin"))),
        ];
        let login = login.map(|(name, value)| (name.to_string(), value.into()));
        let more = env
            .iter()
            .map(|(name, value)| (name.to_string(), value.into()));
        driver.host_env = Some(login.into_iter().chain(more).collect());
        let ca_bundle = ca.map(|name| dir.path().join("heph/machine").join(name));
        Self {
            dir,
            driver,
            ca_bundle,
        }
    }

    /// The `runner.json` of `//pkg:env`, whose declared file has the content `nix`.
    async fn try_run(&self, config: &[(&str, Value)], nix: &str) -> anyhow::Result<String> {
        let sandbox = self.dir.path().join("sandbox");
        if sandbox.exists() {
            std::fs::remove_dir_all(&sandbox).expect("remove the last sandbox");
        }
        let package = sandbox.join("ws/pkg");
        std::fs::create_dir_all(&package).expect("mkdir");
        std::fs::write(package.join("devenv.nix"), nix).expect("write devenv.nix");
        let def = try_parse(&self.driver, "//pkg:env", config.iter().cloned()).await?;
        let (dir, ca_bundle) = (self.dir.path(), self.ca_bundle.as_deref());
        let ctoken = StdCancellationToken::new();
        let ran = run_with_cas(&self.driver, dir, true, &def, ca_bundle, &ctoken);
        ran.await.0?;
        Ok(std::fs::read_to_string(package.join(OUT_FILE)).expect("runner.json"))
    }

    async fn run(&self, mode: &str, nix: &str) -> String {
        let json = self.try_run(&[("mode", text(mode))], nix).await;
        json.expect("run")
    }
}

const MODES: [&str; 2] = ["wrap", "session"];

fn text(value: &str) -> Value {
    Value::String(value.to_string())
}

fn list(values: &[&str]) -> Value {
    Value::List(values.iter().map(|value| text(value)).collect())
}

/// The hashes or the values that `json` has of the environment.
fn recorded(json: &str) -> serde_json::Map<String, serde_json::Value> {
    let json: serde_json::Value = serde_json::from_str(json).expect("json");
    let config = &json["config"];
    let vars = match json["runner"].as_str() {
        Some("wrap") => &config["env"],
        _ => &config["recorded_env"]["vars"],
    };
    vars.as_object().expect("an object").clone()
}

/// Without this, a value of the user or the machine is in the keys of all targets
/// that use the runner, and nobody has a cache hit from anybody else.
#[tokio::test]
async fn two_users_on_two_machines_get_the_same_file() {
    let tools = Tools::new();
    let own = [
        ("NIX_SSL_CERT_FILE", "/etc/nix.pem"),
        ("SSL_CERT_FILE", "/etc/own.pem"),
        ("SSL_CERT_DIR", "/etc/certs"),
        ("CURL_CA_BUNDLE", "/etc/curl.pem"),
        ("NIX_PATH", "nixpkgs=/n"),
    ];
    let users = [
        User::new(&tools, "al", None, &[]),
        User::new(&tools, "bo", Some("one.pem"), &[]),
        User::new(&tools, "cy", Some("another.pem"), &[]),
        User::new(&tools, "robert", None, &own),
        User::new(&tools, "di", Some("one.pem"), &own),
    ];
    // The variable that heph does not know gets a copy of the CA's path.
    let nix = "put APP stable\nput CACHE \"$PWD/cache\"\nput COPY \"${SSL_CERT_FILE-}\"";
    for mode in MODES {
        let file = users[0].run(mode, nix).await;
        for user in &users[1..] {
            let dir = user.dir.path();
            assert_eq!(user.run(mode, nix).await, file, "{mode} {dir:?}");
        }
        let names: Vec<_> = recorded(&file).into_iter().map(|(name, _)| name).collect();
        assert_eq!(
            names,
            ["APP", "COPY", "NIX_CFLAGS_COMPILE", "PATH"],
            "{mode}"
        );
    }
}

/// These bytes are in the key of each target that uses the runner. A change here
/// builds all of them again, for everybody.
#[tokio::test]
async fn the_bytes_of_runner_json() {
    let tools = Tools::new();
    let al = User::new(&tools, "al", Some("one.pem"), &[]);
    for (mode, golden) in [
        ("wrap", include_str!("run_tests/wrap.json")),
        ("session", include_str!("run_tests/session.json")),
    ] {
        let file = al.run(mode, "put APP stable").await;
        let file = file.replace(&al.driver.devenv_bin, "<devenv>");
        assert_eq!(file, golden.trim_end(), "{mode}: {file}");
        hexecrunner::config::RunnerConfig::parse(file.as_bytes(), "//pkg:env")
            .expect("heph accepts the file");
    }
}

/// The names come from the target and never from the host. Otherwise the way into
/// a session, which is in the keys, differs per machine.
#[tokio::test]
async fn devenv_lets_only_the_ca_variables_and_pass_env_into_the_shell() {
    let cas = "NIX_SSL_CERT_FILE,SSL_CERT_FILE,SSL_CERT_DIR,CURL_CA_BUNDLE";
    let tools = Tools::new();
    let host = [("SET", "of-the-host"), ("SSL_CERT_FILE", "/etc/own.pem")];
    let al = User::new(&tools, "al", None, &host);

    let plain = al.run("wrap", "").await;
    let print_env = r"printf '\0heph-env\0' && env -0 && printf '\0heph-env-end\0'";
    let command = ["shell", "--clean", cas, "--", "sh", "-c", print_env];
    assert_eq!(tools.args(), command);
    assert!(!plain.contains("of-the-host"), "{plain}");

    let config = [
        ("pass_env", list(&["UNSET", "SET", "SSL_CERT_FILE"])),
        ("profile", text("ci")),
    ];
    let passed = al.try_run(&config, "").await.expect("run");
    let names = format!("{cas},SET,UNSET");
    let args = [
        "--profile",
        "ci",
        "shell",
        "--clean",
        &names,
        "--",
        "sh",
        "-c",
        print_env,
    ];
    assert_eq!(tools.args(), args);
    let env = recorded(&passed);
    assert_eq!(env["SET"], "of-the-host");
    assert!(!env.contains_key("UNSET"));
}

/// The targets need the variable, but its value is different on each machine.
#[tokio::test]
async fn a_ca_variable_in_pass_env_reaches_targets_and_no_key() {
    let tools = Tools::new();
    let users = [
        User::new(&tools, "al", None, &[]),
        User::new(&tools, "bo", None, &[("SSL_CERT_FILE", "/etc/own.pem")]),
        User::new(&tools, "cy", Some("one.pem"), &[]),
    ];
    for mode in MODES {
        let config = [
            ("mode", text(mode)),
            ("pass_env", list(&["SSL_CERT_FILE"])),
            // The default has HOME and PATH, whose values are in the runner's own key.
            ("launch_pass_env", list(&["NIX_PATH"])),
        ];
        let mut seen = BTreeSet::new();
        for user in &users {
            let def = try_parse(&user.driver, "//pkg:env", config.iter().cloned()).await;
            let nix = "put COPY \"${SSL_CERT_FILE-}\"";
            let file = user.try_run(&config, nix).await.expect("run");
            seen.insert((def.expect("parse").hash, file));
        }
        let [(_, file)] = &Vec::from_iter(seen)[..] else {
            panic!("{mode}: the machines have different keys or files")
        };
        let json: serde_json::Value = serde_json::from_str(file).expect("json");
        let at_run = &json["config"]["runtime_pass_env"];
        assert_eq!(at_run, &serde_json::json!(["SSL_CERT_FILE"]), "{file}");
    }
}

/// The command needs the CA, but its value is different on each machine.
#[tokio::test]
async fn a_ca_variable_in_launch_pass_env_has_only_its_name_in_keys() {
    let tools = Tools::new();
    let config = [
        ("mode", text("session")),
        ("launch_pass_env", list(&["SSL_CERT_FILE"])),
    ];
    let mut seen = BTreeSet::new();
    for env in [&[][..], &[("SSL_CERT_FILE", "/etc/own.pem")]] {
        let al = User::new(&tools, "al", None, env);
        let def = try_parse(&al.driver, "//pkg:env", config.iter().cloned()).await;
        let file = al.try_run(&config, "").await.expect("run");
        assert!(!file.contains("/etc/own.pem"), "{file}");
        seen.insert((def.expect("parse").hash, file));
    }
    assert_eq!(seen.len(), 1, "{seen:?}");
}

/// The recorded run has no CA on any machine. Otherwise only the machines that
/// set no CA variable record the default of `devenv.nix`.
#[tokio::test]
async fn a_default_for_a_ca_variable_gives_the_same_file_on_every_machine() {
    let tools = Tools::new();
    let own = [("SSL_CERT_FILE", "/etc/own.pem")];
    let users = [
        User::new(&tools, "al", Some("one.pem"), &[]),
        User::new(&tools, "bo", None, &own),
        User::new(&tools, "cy", Some("one.pem"), &own),
        User::new(&tools, "di", None, &[]),
    ];
    let nix = "put SSL_CERT_FILE \"${SSL_CERT_FILE:-/no-store/default.pem}\"";
    for mode in MODES {
        let mut files = BTreeSet::new();
        for user in &users {
            files.insert(user.run(mode, nix).await);
        }
        let [file] = &Vec::from_iter(files)[..] else {
            panic!("{mode}: the machines have different files")
        };
        assert!(recorded(file).contains_key("SSL_CERT_FILE"), "{file}");
    }
}

/// A heph that starts in the project's own shell has the values that `devenv.nix`
/// sets. If the plugin takes them for the host's, a new CA file moves no key.
#[tokio::test]
async fn a_ca_file_of_devenv_nix_is_recorded_also_when_the_host_has_the_same() {
    let tools = Tools::new();
    let same = [("NIX_SSL_CERT_FILE", "/corp/1.pem")];
    let users = [
        User::new(&tools, "al", None, &[]),
        User::new(&tools, "bo", None, &same),
        User::new(&tools, "cy", Some("one.pem"), &same),
    ];
    for mode in MODES {
        let mut files = BTreeSet::new();
        for user in &users {
            let one = user.run(mode, "put NIX_SSL_CERT_FILE /corp/1.pem").await;
            let two = user.run(mode, "put NIX_SSL_CERT_FILE /corp/2.pem").await;
            let (of_one, of_two) = (recorded(&one), recorded(&two));
            let name = "NIX_SSL_CERT_FILE";
            assert!(of_one.contains_key(name), "{mode}: {one}");
            assert_ne!(of_one[name], of_two[name], "{mode}");
            files.insert((one, two));
        }
        assert_eq!(files.len(), 1, "{mode}: {files:?}");
    }
}

#[tokio::test]
async fn the_file_moves_with_the_environment_and_only_then() {
    let tools = Tools::new();
    let al = User::new(&tools, "al", None, &[]);
    let nix = "put APP one\nput shellHook 'umask 022'";
    for mode in MODES {
        let before = al.run(mode, nix).await;
        assert_eq!(al.run(mode, nix).await, before, "{mode}: nothing changed");
        for changed in [
            "put APP two\nput shellHook 'umask 022'",
            "put APP one\nput shellHook 'umask 022'\nput NEW value",
            // Sets no variable.
            "put APP one\nput shellHook 'umask 027'",
        ] {
            assert_ne!(al.run(mode, changed).await, before, "{mode}: {changed}");
        }
    }
}

/// `enterShell` and `env` write to the same output. Without a mark between them,
/// the text becomes a part of the first variable's name. The file then lacks that
/// variable, and the check of a session refuses to run any target.
#[tokio::test]
async fn text_that_enter_shell_prints_is_not_in_the_file() {
    let tools = Tools::new();
    let al = User::new(&tools, "al", None, &[]);
    // The first variable of the output is one that the file has.
    tools.devenv(&DEVENV.replacen("old=$IFS", "put FIRST one\nold=$IFS", 1));
    for mode in MODES {
        let silent = recorded(&al.run(mode, "").await);
        assert!(silent.contains_key("FIRST"), "{mode}: {silent:?}");
        for prints in ["echo hello", "printf hello", r"printf 'A=\nB=\0C=\0'"] {
            let file = al.run(mode, prints).await;
            assert_eq!(recorded(&file), silent, "{mode}: {prints}");
        }
    }
}

/// A service that `enterShell` starts can print at any time. Without a mark after the
/// environment, a line with `=` becomes a variable of all targets.
#[tokio::test]
async fn text_that_a_background_job_prints_is_not_in_the_file() {
    let tools = Tools::new();
    // The job prints once the environment is out.
    let env = "cat \"$VARS\"; : > \"$VARS.printed\"";
    script(&tools.0.path().join("devenv.shell/env"), env);
    let al = User::new(&tools, "al", None, &[]);
    let job = "rm -f \"$0.vars.printed\"\n\
               (until [ -e \"$0.vars.printed\" ]; do sleep 0.01; done; echo A=1) &";
    for mode in MODES {
        let silent = recorded(&al.run(mode, "").await);
        let file = al.run(mode, job).await;
        assert_eq!(recorded(&file), silent, "{mode}");
    }
}

/// A session can do more than set variables, and nothing shows what. So its key
/// has the text of the declared files.
#[tokio::test]
async fn a_comment_in_a_declared_file_moves_the_file_of_a_session_only() {
    let tools = Tools::new();
    let al = User::new(&tools, "al", None, &[]);
    let (nix, with_comment) = ("put APP one", "put APP one # a comment");
    let wrap = al.run("wrap", nix).await;
    assert_eq!(al.run("wrap", with_comment).await, wrap);
    let session = al.run("session", nix).await;
    assert_ne!(al.run("session", with_comment).await, session);
}

/// Keeps the messages of all warnings.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Message(String);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        self.0.lock().expect("lock").push(message.0);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// Without the warning, nobody knows why a target does not see the variable.
#[tokio::test]
async fn one_warning_names_the_dropped_variables() {
    let tools = Tools::new();
    let al = User::new(&tools, "al", None, &[]);
    // While there is only one subscriber, a test on another thread, which has none,
    // can turn the warning off for the whole process.
    let _second = tracing::Dispatch::new(Warnings::default());
    let nix = "put CACHE \"$PWD/cache\"\nput DATA \"$HOME/data\"\nput APP stable";
    for mode in MODES {
        let warnings = Warnings::default();
        let guard = hcore::blocking::set_default(&tracing::Dispatch::new(warnings.clone()));
        let file = al.run(mode, nix).await;
        drop(guard);
        let vars = recorded(&file);
        assert!(vars.contains_key("APP"), "{mode}: {file}");
        assert!(!vars.contains_key("CACHE") && !vars.contains_key("DATA"));
        let warnings = warnings.0.lock().expect("lock").clone();
        let ours: Vec<_> = warnings.iter().filter(|w| w.contains("devenv")).collect();
        assert_eq!(
            ours,
            [
                "devenv: not passed to targets because they name your project, home or temp \
                 folder: CACHE, DATA"
            ],
            "{mode}"
        );
    }
}

/// Another version of devenv can open another environment. A cached `runner.json` of
/// the old version then makes heph refuse every session.
#[tokio::test]
async fn another_devenv_behind_the_same_name_runs_the_runner_again() {
    let tools = Tools::new();
    let mut al = User::new(&tools, "al", None, &[]);
    let bin = al.dir.path().join("home/bin/devenv");
    std::fs::create_dir_all(bin.parent().expect("a folder")).expect("mkdir");
    al.driver.devenv_bin = "devenv".to_string();
    let hash = async |al: &User| {
        let def = try_parse(&al.driver, "//pkg:env", []).await;
        def.expect("parse").hash
    };
    let version = |of: &str| {
        let at = tools.0.path().join(of).join("devenv");
        script(&at, "exit 0");
        _ = std::fs::remove_file(&bin);
        std::os::unix::fs::symlink(at, &bin).expect("symlink");
    };

    let missing = hash(&al).await;
    version("one");
    let one = hash(&al).await;
    version("two");
    let two = hash(&al).await;
    version("one");
    assert!(missing != one && one != two, "each has its own hash");
    assert_eq!(hash(&al).await, one);

    // The keys of an older heph never change.
    al.driver.has_recorded_env = false;
    let before = hash(&al).await;
    version("two");
    assert_eq!(hash(&al).await, before);
}

/// The command does not get the `PATH` of heph, so a program there says nothing about
/// what it runs.
#[test]
fn a_program_is_looked_up_only_on_the_path_of_the_command() {
    let path = |value: &str| [("PATH".into(), value.into())];
    let found = resolved_bin("sh", &path("/no-such-folder:/bin"));
    assert!(found.is_some_and(|sh| sh.is_absolute()));
    assert_eq!(resolved_bin("sh", &path("/no-such-folder")), None);
    assert_eq!(resolved_bin("sh", &[]), None);
    assert!(resolved_bin("/bin/sh", &[]).is_some());
}

/// The file is in keys, and the path of devenv differs per machine.
#[tokio::test]
async fn the_file_does_not_have_the_path_of_devenv() {
    let tools = Tools::new();
    let mut al = User::new(&tools, "al", None, &[]);
    let bin = al.dir.path().join("home/bin");
    std::fs::create_dir_all(&bin).expect("mkdir");
    let link = bin.join("devenv");
    std::os::unix::fs::symlink(tools.0.path().join("devenv"), link).expect("symlink");
    tools.devenv(&DEVENV.replace("$0", &tools.0.path().join("devenv").display().to_string()));
    al.driver.devenv_bin = "devenv".to_string();
    for mode in MODES {
        let file = al.run(mode, "put APP stable").await;
        for folder in [tools.0.path(), al.dir.path()] {
            let real = folder.canonicalize().expect("canonicalize");
            for folder in [folder, &real] {
                assert!(!file.contains(&*folder.to_string_lossy()), "{mode}: {file}");
            }
        }
    }
}

/// devenv has the same exit code for a bad argument and for other mistakes, so the
/// advice comes only if `--clean` is the reason.
#[tokio::test]
async fn a_devenv_without_clean_gives_advice_to_upgrade() {
    let tools = Tools::new();
    let al = User::new(&tools, "al", None, &[]);
    let advice = "does not have the option `--clean`";
    let refuses = "case \" $* \" in *' --clean '*) echo \"unexpected argument '--clean'\" >&2; \
                   exit 2;; esac";
    let has_it = "case \"$*\" in *--help*) exit 0;; esac\necho 'no such profile' >&2\nexit 2";
    for mode in MODES {
        for (body, advises) in [(refuses, true), (has_it, false)] {
            tools.devenv(body);
            let failed = al.try_run(&[("mode", text(mode))], "").await;
            let message = format!("{:#}", failed.expect_err("devenv fails"));
            assert_eq!(message.contains(advice), advises, "{mode}: {message}");
        }
    }
}

#[tokio::test]
async fn names_that_devenv_cannot_take_and_contradictions_are_refused() {
    let tools = Tools::new();
    let al = User::new(&tools, "al", None, &[]);
    let not_a_name = |name: &str| format!("{name:?} in `pass_env` is not the name of a variable");
    for (config, says) in [
        (vec![("pass_env", list(&["A,B"]))], not_a_name("A,B")),
        (vec![("pass_env", list(&["A=B"]))], not_a_name("A=B")),
        (vec![("pass_env", list(&[""]))], not_a_name("")),
        (
            vec![
                ("pass_env", list(&["A"])),
                ("runtime_pass_env", list(&["B", "A"])),
            ],
            "\"A\" is in `pass_env` and in `runtime_pass_env`".to_string(),
        ),
    ] {
        let refused = try_parse(&al.driver, "//pkg:env", config).await;
        let message = format!("{:#}", refused.map(drop).expect_err("refused"));
        assert!(message.contains(&says), "{message}");
    }
}

/// Targets never get these variables. Without the error, nothing says so.
#[tokio::test]
async fn a_name_that_targets_never_get_is_refused() {
    let tools = Tools::new();
    let al = User::new(&tools, "al", None, &[]);
    for option in ["pass_env", "runtime_pass_env"] {
        for name in ["NIX_BUILD_CORES", "SHELLOPTS", "TMPDIR", "shellHook"] {
            let config = [(option, list(&["A", name]))];
            let refused = try_parse(&al.driver, "//pkg:env", config).await;
            let message = format!("{:#}", refused.map(drop).expect_err(name));
            let says = format!("{name:?} in `{option}` has no effect");
            assert!(message.contains(&says), "{message}");
        }
        let config = [(option, list(&["SSL_CERT_FILE"]))];
        let accepted = try_parse(&al.driver, "//pkg:env", config).await;
        accepted.expect("a CA variable");
    }
}

/// Without the error, targets run without a variable that the user declared, and
/// nothing says so.
#[tokio::test]
async fn a_host_value_in_pass_env_that_is_not_utf8_is_refused_by_name() {
    use std::os::unix::ffi::OsStringExt as _;
    let tools = Tools::new();
    let mut al = User::new(&tools, "al", None, &[]);
    let value = OsString::from_vec(b"secret\xff".to_vec());
    let env = al.driver.host_env.as_mut().expect("the login");
    env.insert("NOT_TEXT".to_string(), value);
    try_parse(&al.driver, "//pkg:env", [])
        .await
        .expect("nobody needs it");
    let config = [("pass_env", list(&["NOT_TEXT"]))];
    let refused = try_parse(&al.driver, "//pkg:env", config).await;
    let message = format!("{:#}", refused.map(drop).expect_err("refused"));
    assert!(message.contains("\"NOT_TEXT\""), "{message}");
    assert!(!message.contains("secret"), "{message}");
}

/// An older heph cannot do what the new options say. If it ignored one, a target
/// would run without the variable.
#[tokio::test]
async fn an_older_heph_refuses_the_new_options() {
    let tools = Tools::new();
    let mut al = User::new(&tools, "al", None, &[]);
    al.driver.has_recorded_env = false;
    for option in ["launch_pass_env", "runtime_pass_env"] {
        let config = [(option, list(&["A"]))];
        let refused = try_parse(&al.driver, "//pkg:env", config).await;
        let message = format!("{:#}", refused.map(drop).expect_err("refused"));
        assert!(message.contains(option), "{message}");
    }
}
