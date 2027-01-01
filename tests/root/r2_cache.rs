//! Guards on the caches that CI keeps in R2 (`.github/workflows/r2-cache.sh` and
//! `nix-cache.sh`).
//!
//! GitHub's cache isolates branches, and the bucket does not. What a PR wrote
//! there, `master` would build a release from. So the workflow itself must keep
//! every save to `master`, and nothing but these tests notices when a step does
//! not.

use serde_yaml::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
}

/// Every step of `heph.yml`'s jobs and of the `setup-nix` action.
fn steps() -> Vec<Value> {
    let read = |path: &str| -> Value {
        let text = std::fs::read_to_string(repo(path)).expect("read a workflow");
        serde_yaml::from_str(&text).expect("parse a workflow")
    };
    let of = |v: &Value| -> Vec<Value> {
        v.get("steps")
            .and_then(Value::as_sequence)
            .cloned()
            .unwrap_or_default()
    };
    let workflow = read(".github/workflows/heph.yml");
    let jobs = workflow
        .get("jobs")
        .and_then(Value::as_mapping)
        .expect("heph.yml has jobs");
    let action = read(".github/actions/setup-nix/action.yml");
    let mut steps: Vec<Value> = jobs.iter().flat_map(|(_, job)| of(job)).collect();
    steps.extend(of(action.get("runs").expect("the action has `runs`")));
    steps
}

fn text<'a>(step: &'a Value, key: &str) -> &'a str {
    step.get(key).and_then(Value::as_str).unwrap_or_default()
}

#[test]
fn only_master_saves_a_cache() {
    let saves: Vec<Value> = steps()
        .into_iter()
        .filter(|s| text(s, "run").contains("-cache.sh save"))
        .collect();
    assert_eq!(saves.len(), 3, "the Nix store, the crates and the Go cache");
    for step in saves {
        let cond = text(&step, "if");
        assert!(
            cond.contains("github.ref == 'refs/heads/master' && ") && !cond.contains("||"),
            "`{}` must save on master only, or a PR can write what a release is \
             built from. Its condition: {cond}",
            text(&step, "name")
        );
    }
}

/// Without the secret a job still passes, but starts cold: nothing turns red.
#[test]
fn every_job_can_read_the_caches() {
    let setups: Vec<Value> = steps()
        .into_iter()
        .filter(|s| text(s, "uses") == "./.github/actions/setup-nix")
        .collect();
    assert!(setups.len() > 5, "found {} setup-nix steps", setups.len());
    for step in setups {
        let secret = step
            .get("with")
            .and_then(|w| w.get("r2-secret"))
            .and_then(Value::as_str);
        assert_eq!(secret, Some("${{ secrets.CF_SSCACHE }}"), "{step:?}");
    }
}

/// An `actions/cache` step would bring back the 10 GB limit that these replace.
#[test]
fn no_step_uses_the_github_cache() {
    for step in steps() {
        let uses = text(&step, "uses");
        assert!(
            !uses.starts_with("actions/cache") && !uses.contains("cache-nix-action"),
            "{uses}: use r2-cache.sh"
        );
    }
}

/// A fork's PR has no secret, and an outage can take the bucket away. Neither may
/// fail a job, and a restore must always say what it found.
#[test]
fn an_absent_cache_never_fails_a_job() {
    let dir = tempfile::tempdir().expect("tempdir");
    for script in ["r2-cache.sh", "nix-cache.sh"] {
        for secret in ["", "secret"] {
            let output = dir.path().join("output");
            let run = |args: &[&str]| {
                let status = Command::new("bash")
                    .arg(repo(".github/workflows").join(script))
                    .args(args)
                    .current_dir(dir.path())
                    .env("HOME", dir.path())
                    .env("RUNNER_TEMP", dir.path())
                    .env("GITHUB_OUTPUT", &output)
                    .env("R2_SECRET", secret)
                    // Nothing listens there, so every request is refused.
                    .env("R2_ENDPOINT", "http://127.0.0.1:1")
                    .output()
                    .expect("run bash");
                assert!(
                    status.status.success(),
                    "{script} {args:?} with secret {secret:?}: {}",
                    String::from_utf8_lossy(&status.stderr)
                );
            };
            let restore: &[&str] = match script {
                "r2-cache.sh" => &["restore", "cargo", "key"],
                _ => &["restore", "key"],
            };
            run(restore);
            let said = std::fs::read_to_string(&output).expect("read the output");
            assert_eq!(said, "hit=none\n", "{script} with secret {secret:?}");
            std::fs::remove_file(&output).expect("remove the output");
            if script == "r2-cache.sh" {
                run(&["save", "cargo", "key", "absent"]);
            }
        }
    }
}
