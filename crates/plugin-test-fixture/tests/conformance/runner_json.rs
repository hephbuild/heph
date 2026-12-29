//! The `runner.json` that the drivers of the devenv and OCI plugins write. Its
//! bytes, and so the runner's fingerprint, are in the key of every target that
//! runs there: a difference would build all of them again, or not build them
//! when it has to.
//!
//! The drivers are the real ones, in the fixture's library. A script stands in
//! for the tool that they ask, as in `recorded_hashes` of `crates/e2e`, which
//! holds the bytes themselves.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::driver::def;
use crate::link::{Link as _, Load, Protocol, newest};
use crate::timeout::engine;
use anyhow::Context as _;
use hcore::hartifactcontent::WalkEntryKind;
use hengine::engine::{Engine, OutputMatcher, ResultOptions};
use hmodel::htaddr::parse_addr;
use hplugin::function::FunctionSlot;
use serde_json::{Value as Json, json};
use std::collections::BTreeSet;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const RUNNER: &str = "//p:runner";
const USER: &str = "//p:user";

/// A runner target, and what its tool answers.
struct Runner {
    name: &'static str,
    /// The option of the fixture that says where the tool is, and with it whose driver it is.
    tool: &'static str,
    says: &'static [u8],
    config: Json,
}

/// What heph has of a runner target.
#[derive(Debug, PartialEq)]
struct Made {
    text: String,
    /// The def hash and the key of the runner target, then those of a target that runs there.
    keys: Vec<(Vec<u8>, String)>,
}

async fn keys_of(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<(Vec<u8>, String)> {
    let (rs, addr) = (engine.new_state(), parse_addr(addr)?);
    let def = Arc::clone(engine).get_def(rs.clone(), &addr).await?;
    let hashin = Arc::clone(engine).meta(rs, &addr).await?.hashin;
    Ok((def.target_def.hash.clone(), hashin))
}

/// Builds `runner` in the workspace `dir/checkout`, whose cache is empty.
async fn made(dir: &Path, runner: &Runner, checkout: &str) -> anyhow::Result<Made> {
    let (root, tool, ran) = (dir.join(checkout), dir.join("tool"), dir.join("ran"));
    std::fs::create_dir_all(&root)?;
    std::fs::write(dir.join("says"), runner.says)?;
    std::fs::write(&ran, "")?;

    let input = json!({"ref": {"ref": RUNNER}, "mode": "Standard", "origin": "Deps",
                       "origin_id": "runner", "hashed": true, "runtime": true});
    let spec = |addr: &str, driver: &str, config: &Json| {
        let spec = json!({"addr": addr, "driver": driver, "config": config});
        json!([{"reply": {"spec": spec}}])
    };
    let script = json!({
        "provider": {"get": {
            RUNNER: spec(RUNNER, "fixture.runner", &runner.config),
            USER: spec(USER, "fixture.d", &json!({})),
        }},
        "drivers": {"d": {"parse": {USER: [{"reply": def(USER, &json!({"inputs": [input]}))}]}}},
    });
    std::fs::write(dir.join("script.json"), script.to_string())?;
    let files = [
        ("script", "script.json"),
        ("journal", "journal"),
        (runner.tool, "tool"),
    ];
    let options = files.map(|(key, file)| (key.to_owned(), json!(dir.join(file))));

    let number = newest()?;
    let loaded = Protocol { number }.load(Load {
        name: "fixture".to_owned(),
        root: root.clone(),
        home: root.join(".heph"),
        options: options.into(),
        functions: FunctionSlot::new(),
        assets: None,
    })?;
    let engine = engine(&root, loaded)?;
    let addr = parse_addr(RUNNER)?;
    let all = ResultOptions::default();
    let result = Arc::clone(&engine)
        .result_addr(engine.new_state(), &addr, OutputMatcher::All, &all)
        .await?;
    let mut files = Vec::new();
    for artifact in &result.artifacts {
        for entry in artifact.walk()? {
            if let WalkEntryKind::File { mut data, .. } = entry?.kind {
                let mut text = String::new();
                data.read_to_string(&mut text)?;
                files.push(text);
            }
        }
    }
    drop(result);
    let text = files.pop().context("no runner.json")?;
    anyhow::ensure!(files.is_empty(), "more than one file: {files:?}");
    let keys = vec![
        keys_of(&engine, RUNNER).await?,
        keys_of(&engine, USER).await?,
    ];
    drop(engine);

    let asked = std::fs::read_to_string(&ran)?;
    // An OCI runner is never cached, and the key of `USER` is of another request.
    let wanted = if runner.tool == "docker" { "xx" } else { "x" };
    anyhow::ensure!(asked == wanted, "{tool:?} is asked {asked:?}");
    // The next one finds nothing of it, under the same paths.
    std::fs::rename(root.join(".heph"), unused(dir)?)?;
    Ok(Made { text, keys })
}

/// A path in `dir` that nothing has.
fn unused(dir: &Path) -> anyhow::Result<PathBuf> {
    let mut paths = (0..).map(|n| dir.join(format!("done-{n}")));
    paths.find(|path| !path.exists()).context("a free name")
}

/// Answers with the file `says`, and `devenv` also with what it was asked.
fn stand_in(dir: &Path) -> anyhow::Result<()> {
    let at = |name: &str| dir.join(name).display().to_string();
    let script = format!(
        "#!/bin/sh\nprintf x >> '{}'\n[ \"$1\" = image ] || printf 'ARGS=%s\\0' \"$*\"\n\
         exec /bin/cat '{}'\n",
        at("ran"),
        at("says")
    );
    std::fs::write(dir.join("tool"), script)?;
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(dir.join("tool"), mode)?;
    Ok(())
}

fn oci() -> Runner {
    Runner {
        name: "oci",
        tool: "docker",
        says: b"sha256:0123456789abcdef\n",
        config: json!({"image": "r.example/a:b", "run_args": ["--network=none", "--env=A=\u{e4}"]}),
    }
}

/// Each way that a fingerprint comes about: of the variables that devenv says, whatever is in them; of
/// the profile that it says; and of the image that docker says.
fn runners() -> [Runner; 5] {
    let unset = json!(["HEPH_FIXTURE_UNSET"]);
    [
        Runner {
            name: "wrap",
            tool: "devenv",
            says: b"Z=last\0A=st\xc3\xa4ble\0EMPTY=\0EQ=a=b=\0LINES= one\n\ttwo\n\0QUOTE=\"\\\0\
                    NOT_TEXT=\xff\0PATH=/tools/bin\0",
            config: json!({"pass_env": unset}),
        },
        Runner {
            name: "wrap, one variable is another",
            tool: "devenv",
            says: b"Z=last\0A=st\xc3\xa4ble\0EMPTY= \0EQ=a=b=\0LINES= one\n\ttwo\n\0QUOTE=\"\\\0\
                    NOT_TEXT=\xff\0PATH=/tools/bin\0",
            config: json!({"pass_env": unset}),
        },
        Runner {
            name: "wrap, with a profile",
            tool: "devenv",
            says: b"A=1\0DEVENV_PROFILE=/profiles/0a1b-devenv-profile\0",
            config: json!({"pass_env": unset}),
        },
        // Has the package's path in it, and what this test's own environment says.
        Runner {
            name: "session",
            tool: "devenv",
            says: b"A=1\0",
            config: json!({"mode": "session", "profile": "ci", "root": "", "pass_env": ["PATH"]}),
        },
        oci(),
    ]
}

/// What the tool says of the environment is the runner's fingerprint, and that is in the key of each
/// target that runs there.
#[tokio::test(flavor = "multi_thread")]
async fn each_runner_has_a_fingerprint_and_its_targets_a_key_of_their_own() -> anyhow::Result<()> {
    let dir = hcore::fsutil::tempdir()?;
    stand_in(dir.path())?;
    let mut prints = BTreeSet::new();
    let mut keys = BTreeSet::new();
    let runners = runners();
    for runner in &runners {
        let made = made(dir.path(), runner, "root").await;
        let made = made.context(runner.name)?;
        let json: Json = serde_json::from_str(&made.text)?;
        prints.insert(json["fingerprint"].to_string());
        keys.extend(made.keys.last().cloned());
    }
    assert_eq!(prints.len(), runners.len(), "{prints:?}");
    assert_eq!(keys.len(), runners.len(), "the keys of {USER}");
    for whole in [
        "\"devenv:0a1b-devenv-profile\"",
        "\"oci:sha256:0123456789abcdef\"",
    ] {
        assert!(prints.contains(whole), "{whole} is not in {prints:?}");
    }
    Ok(())
}

/// A `runner.json` names neither the workspace's root nor heph's home, so a runner and the targets that
/// run there have one key in every checkout.
#[tokio::test(flavor = "multi_thread")]
async fn two_checkouts_have_one_runner_json_and_one_key() -> anyhow::Result<()> {
    let dir = hcore::fsutil::tempdir()?;
    stand_in(dir.path())?;
    for runner in &runners() {
        let name = runner.name;
        let here = made(dir.path(), runner, "root").await.context(name)?;
        let there = made(dir.path(), runner, "elsewhere/ws").await;
        assert_eq!(there.context(name)?, here, "{name}");
    }
    Ok(())
}
