use super::*;
use serde::Deserialize as _;

fn def(mode: Mode) -> DevenvDef {
    DevenvDef {
        mode,
        root: String::new(),
        profile: String::new(),
        pass_env: BTreeMap::new(),
        shell_names: BTreeSet::new(),
        launch_pass_env: BTreeMap::from([("PATH".to_owned(), None)]),
        runtime_pass_env: BTreeSet::new(),
    }
}

/// What devenv opens for the user `user`, with `more` variables.
fn capture(user: &str, more: &[(&str, &str)]) -> Capture {
    let home = format!("/home/{user}");
    let project = format!("{home}/work");
    let ca = format!("{home}/ca.pem");
    let hook = format!("source {project}/.devenv/load\necho hello");
    let path = format!("/nix/store/tools/bin:{home}/bin:/usr/bin");
    let own = [
        ("DEVENV_ROOT", project.as_str()),
        ("SHELL", user),
        ("PWD", &project),
        ("CARGO_INSTALL_ROOT", &project),
        ("PIP_CERT", &ca),
        ("PATH", &path),
        ("shellHook", &hook),
        ("GOFLAGS", "-mod=mod"),
    ];
    let env0 = own.iter().chain(more);
    let env0: String = env0.map(|(k, v)| format!("{k}={v}\0")).collect();
    let folder = |label, path: String| Folder {
        label,
        path: path.into(),
    };
    Capture {
        env0: env0.into_bytes(),
        folders: vec![folder("project", project), folder("home", home)],
        files: None,
    }
}

fn config(def: &DevenvDef, capture: Capture) -> (String, serde_json::Value) {
    let recorded = Recorded::new(def, capture);
    let launch = ["devenv", "shell", "--"].map(ToOwned::to_owned).into();
    let config = recorded.config(def, launch, ".".to_owned());
    (recorded.fingerprint, config.expect("config"))
}

/// Text of `enterShell` can hold the marks too, and a background job of it can print
/// at any time. Without both marks there is no whole environment, and a part of one
/// would give a runner that lacks variables.
#[test]
fn the_environment_is_between_the_last_two_marks() {
    let start = "\0heph-env\0";
    let end = "\0heph-env-end\0";
    for output in [
        format!("hello{start}X={end}{start}A=1\0{end}"),
        format!("{start}A=1\0{end}B=2\n"),
        format!("{start}A=1\0{end}B=2\0{end}"),
        // The job was faster than the end mark.
        format!("{start}A=1\0B=2\n{end}"),
    ] {
        let printed = printed_env(output.as_bytes()).expect("both marks");
        assert_eq!(printed, b"A=1\0", "{output:?}");
    }
    for output in [
        "hello\nA=1\0".to_owned(),
        format!("A=1\0{end}"),
        format!("{start}A=1\0"),
        format!("{end}{start}A=1\0"),
    ] {
        printed_env(output.as_bytes()).expect_err(&output);
    }
}

/// devenv can replace the host's value, for example with a folder in its state. The
/// folder differs between the runner target and the session. If the value is
/// recorded, the session refuses every target.
#[test]
fn a_declared_variable_that_devenv_replaces_is_treated_as_any_other() {
    for (name, value, says) in [
        ("GOPATH", "/home/al/work/.devenv/state/go", "GOPATH"),
        ("SHELL", "/bin/bash", "although `pass_env` names them"),
    ] {
        for mode in [Mode::Wrap, Mode::Session] {
            let mut def = def(mode);
            def.pass_env = BTreeMap::from([(name.to_owned(), "/home/al/own".to_owned())]);
            let recorded = Recorded::new(&def, capture("al", &[(name, value)]));
            let kept = recorded.env.contains_key(OsStr::new(name));
            assert!(!kept && recorded.kept.is_empty(), "{mode:?} {name}");
            let warned = recorded.warnings.iter().any(|w| w.contains(says));
            assert!(warned, "{mode:?} {name}: {:?}", recorded.warnings);
        }
    }

    let mut def = def(Mode::Wrap);
    def.pass_env = BTreeMap::from([("GOFLAGS".to_owned(), "-v".to_owned())]);
    let (_, wrap) = config(&def, capture("al", &[]));
    assert_eq!(wrap["env"]["GOFLAGS"], "-mod=mod", "it names no folder");
}

/// `sh`, through which the environment is recorded, adds `posix` to this variable. The
/// shell of a session has another value, so a recorded one refuses every target.
#[test]
fn the_options_of_the_shell_are_not_recorded() {
    let more = [("SHELLOPTS", "braceexpand:hashall:posix")];
    for mode in [Mode::Wrap, Mode::Session] {
        let (_, config) = config(&def(mode), capture("al", &more));
        let vars = match mode {
            Mode::Wrap => &config["env"],
            Mode::Session => &config["recorded_env"]["vars"],
        };
        assert!(vars.get("GOFLAGS").is_some(), "{config}");
        assert_eq!(vars.get("SHELLOPTS"), None, "{config}");
    }
}

/// Without this, a value of the user or the machine is in the keys, and no other
/// user has a cache hit.
#[test]
fn two_users_get_the_same_file() {
    for mode in [Mode::Wrap, Mode::Session] {
        let (al, bo) = (capture("al", &[]), capture("robert", &[]));
        assert_eq!(config(&def(mode), al), config(&def(mode), bo), "{mode:?}");
    }
}

#[test]
fn a_real_change_moves_the_fingerprint() {
    for mode in [Mode::Wrap, Mode::Session] {
        let of = |capture| config(&def(mode), capture).0;
        let before = of(capture("al", &[]));
        for more in [
            ("GOFLAGS", "-mod=vendor"),
            // This line sets no variable.
            ("shellHook", "umask 027"),
            ("SSL_CERT_FILE", "/nix/store/corp.pem"),
        ] {
            assert_ne!(of(capture("al", &[more])), before, "{mode:?} {more:?}");
        }
        let one = of(capture("al", &[("SSL_CERT_FILE", "/nix/store/1.pem")]));
        let two = of(capture("al", &[("SSL_CERT_FILE", "/nix/store/2.pem")]));
        assert_ne!(one, two, "a CA from devenv.nix that changes");
    }
}

#[test]
fn a_wrap_config_has_what_devenv_sets_and_nothing_of_the_machine() {
    let (_, config) = config(&def(Mode::Wrap), capture("al", &[]));
    let env = serde_json::json!({"GOFLAGS": "-mod=mod", "PATH": "/nix/store/tools/bin:/usr/bin"});
    assert_eq!(config["env"], env);
    hexecrunner::config::WrapConfig::deserialize(config).expect("heph reads it");
}

/// JSON cannot hold such a value, and one variable must not stop every target. The
/// warning does not show the value, because it can be a secret.
#[test]
fn a_value_that_is_not_utf8_is_left_out_with_a_warning() {
    let with_bytes = || {
        let mut capture = capture("al", &[]);
        capture.env0.extend(b"NOT_TEXT=secret\xff\0AT_RUN=\xff\0");
        capture
    };
    let mut def = def(Mode::Wrap);
    def.runtime_pass_env = BTreeSet::from(["AT_RUN".to_owned()]);
    let recorded = Recorded::new(&def, with_bytes());
    let says = "devenv: not passed to targets because they are not UTF-8, so runner.json cannot \
                hold them: NOT_TEXT";
    assert_eq!(recorded.warnings.last().expect("a warning"), says);
    let (_, wrap) = config(&def, with_bytes());
    let names: Vec<_> = wrap["env"].as_object().expect("an object").keys().collect();
    assert_eq!(names, ["GOFLAGS", "PATH"]);

    // A session gets the variable from its shell, and the file has only a hash.
    def.mode = Mode::Session;
    let recorded = Recorded::new(&def, with_bytes());
    assert!(!recorded.warnings.iter().any(|w| w.contains("UTF-8")));
}

/// Without the warning, nobody knows why other users have no cache hits.
#[test]
fn a_variable_of_the_user_in_pass_env_has_one_warning() {
    for mode in [Mode::Wrap, Mode::Session] {
        let mut def = def(mode);
        let warnings = |def: &DevenvDef| {
            let warnings = Recorded::new(def, capture("al", &[])).warnings;
            let ours = warnings.into_iter().filter(|w| w.contains("`pass_env`"));
            ours.collect::<Vec<_>>()
        };
        def.pass_env = BTreeMap::from([("GOFLAGS".to_owned(), "-mod=mod".to_owned())]);
        assert_eq!(warnings(&def), [""; 0], "{mode:?}");
        for name in ["USER", "HOME", "SHELL", "PATH", "LOGNAME"] {
            def.pass_env.insert(name.to_owned(), "al".to_owned());
        }
        let warnings = warnings(&def);
        assert_eq!(warnings.len(), 1, "{mode:?}: {warnings:?}");
        for part in [
            "HOME, LOGNAME, PATH, SHELL, USER.",
            "`launch_pass_env`. That list replaces the default one",
            "`runtime_pass_env`",
        ] {
            assert!(warnings[0].contains(part), "{mode:?}: {warnings:?}");
        }
    }
}

#[test]
fn a_session_config_has_hashes_and_no_values() {
    let (_, config) = config(&def(Mode::Session), capture("al", &[]));
    let read = SessionConfig::deserialize(&config).expect("heph reads it");
    let recorded = read.recorded_env.expect("recorded");
    let names: Vec<_> = recorded.vars.keys().collect();
    assert_eq!(names, ["GOFLAGS", "PATH"]);
    assert!(read.drop_env.contains(SHELL_HOOK));
    assert!(!config.to_string().contains("-mod=mod"), "{config}");
}

/// The user declared both, so the rule must not drop them.
#[test]
fn a_declared_variable_reaches_targets_although_it_names_a_folder() {
    let home = [("HOME", "/home/al")];
    let mut keyed = def(Mode::Wrap);
    keyed.pass_env = BTreeMap::from([("HOME".to_owned(), "/home/al".to_owned())]);
    let (with, wrap) = config(&keyed, capture("al", &home));
    assert_eq!(wrap["env"]["HOME"], "/home/al");
    let moved = "/home/al/other";
    keyed.pass_env.insert("HOME".to_owned(), moved.to_owned());
    let (other, _) = config(&keyed, capture("al", &[("HOME", moved)]));
    assert_ne!(with, other, "its value is in the key");
    keyed.mode = Mode::Session;
    let session = |value: &str| {
        let mut def = keyed.clone();
        def.pass_env.insert("HOME".to_owned(), value.to_owned());
        let (_, config) = config(&def, capture("al", &[("HOME", value)]));
        SessionConfig::deserialize(&config).expect("heph reads it")
    };
    let (read, changed) = (session("/home/al"), session("/home/al/other"));
    assert_eq!(read.declared_pass_env, BTreeSet::from(["HOME".to_owned()]));
    // Without a hash, the session accepts a value that is in no key. A name in
    // `runtime_pass_env` also makes heph refuse `key_on = "inputs"`.
    assert_eq!(read.runtime_pass_env, BTreeSet::new());
    let hash = |config: &SessionConfig| {
        let recorded = config.recorded_env.as_ref().expect("recorded");
        recorded.vars.get("HOME").cloned().expect("a hash of HOME")
    };
    assert_ne!(hash(&read), hash(&changed));

    let mut unkeyed = def(Mode::Wrap);
    unkeyed.runtime_pass_env = BTreeSet::from(["PGHOST".to_owned()]);
    let one = config(&unkeyed, capture("al", &[("PGHOST", "/home/al/pg")]));
    let two = config(&unkeyed, capture("al", &[("PGHOST", "/srv/pg")]));
    assert_eq!(one, two, "its value is in no key");
}

/// Only the names that devenv does not always set are worth a warning.
#[test]
fn a_dropped_variable_has_a_warning() {
    let recorded = Recorded::new(&def(Mode::Wrap), capture("al", &[]));
    assert_eq!(
        recorded.warnings,
        [
            "devenv: not passed to targets because they name your project, home or temp folder: \
             CARGO_INSTALL_ROOT, PIP_CERT",
            "devenv: removed from the PATH of targets because they are in your project, home or \
             temp folder: /home/al/bin",
        ]
    );
}

#[test]
fn the_hash_of_the_files_covers_paths_and_content() {
    let hash = |files: &[(&str, &str)]| {
        let dir = tempfile::tempdir().expect("tempdir");
        for (path, content) in files {
            std::fs::write(dir.path().join(path), content).expect("write");
        }
        hash_files(dir.path()).expect("hash")
    };
    let before = hash(&[("devenv.nix", "{}")]);
    assert_eq!(hash(&[("devenv.nix", "{}")]), before, "another folder");
    assert_ne!(hash(&[("devenv.nix", "{} # note")]), before);
    assert_ne!(hash(&[("other.nix", "{}")]), before);
}
