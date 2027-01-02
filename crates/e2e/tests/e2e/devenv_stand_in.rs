//! Targets under a `devenv.runner`, with a script in place of devenv
//! (`docs/EXEC_RUNNERS.md`, "Which host variables a target gets"). The tests with a
//! real devenv are in `devenv_runner`.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::run_json::run_json;
use heph::engine::PluginParts;
use heph::htmatcher::Matcher;
use heph::{pluginbuildfile, pluginexec};
use hmodel::htaddr::parse_addr;
use hplugin_devenv::plugindevenv;
use htestkit::{Workspace, WorkspaceBuilder, artifact_string};
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

/// Prints an environment between the marks that the driver's own command prints.
const DEVENV: &str = r"#!/bin/sh
printf '\0heph-env\0CHANNEL=stable\0PATH=/usr/bin:/bin\0\0heph-env-end\0'
";

/// The folder holds the stand-in, and must live as long as the workspace.
fn workspace() -> anyhow::Result<(tempfile::TempDir, Workspace)> {
    let tools = tempfile::tempdir()?;
    let devenv = tools.path().join("devenv");
    std::fs::write(&devenv, DEVENV)?;
    std::fs::set_permissions(&devenv, std::fs::Permissions::from_mode(0o755))?;
    let bin = serde_yaml::Value::String(devenv.to_string_lossy().into_owned());
    let ws = WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash()))
        .with_plugin("devenv", move |init| {
            let options = [("bin".to_owned(), bin)].into();
            let state = init.home.join("devenv");
            let driver = plugindevenv::Driver::from_options(&options, &state)?;
            Ok(PluginParts::default().with_managed_driver(Box::new(driver)))
        })
        .build()?;
    Ok((tools, ws))
}

fn runner(options: &str) -> String {
    format!("target(name = \"env\", driver = \"devenv.runner\", {options})\n")
}

/// The target `t` in the runner.
fn target(run: &str, options: &str) -> String {
    format!(
        "target(name = \"t\", driver = \"bash\", runner = \"//p:env\", run = \"{run}\", {options})\n"
    )
}

/// The user's own HOME reaches a target only if somebody asks for it. Without an
/// option that gives it, a target that needs it cannot run in the runner.
#[tokio::test]
async fn a_target_gets_home_only_if_it_or_its_runner_names_it() -> anyhow::Result<()> {
    let home = std::env::var("HOME")?;
    let asks = r#"runtime_pass_env = ["HOME"]"#;
    for (case, of_runner, of_target, expected) in [
        ("nobody", "", "", None),
        ("the runner", asks, "", Some(home.as_str())),
        ("the target", "", asks, Some(home.as_str())),
    ] {
        let (_tools, ws) = workspace()?;
        // bash can set `$HOME` itself, so another program prints the environment.
        let print = target(
            "/usr/bin/env > $OUT",
            &format!("out = \"t.txt\", {of_target}"),
        );
        ws.write_build_file("p", &(runner(of_runner) + &print));
        let env = artifact_string(&*ws.run("//p:t").await?);
        let value = |name: &str| env.lines().find_map(|l| l.strip_prefix(name));
        assert_eq!(value("CHANNEL="), Some("stable"), "{case}: {env}");
        assert_eq!(value("HOME="), expected, "{case}: {env}");
    }
    Ok(())
}

/// Without the hint, nobody tells the user why a tool of their own `PATH` is
/// missing.
#[tokio::test]
async fn a_failed_target_shows_the_hint_of_the_devenv_runner_once() -> anyhow::Result<()> {
    let (_tools, ws) = workspace()?;
    ws.write_build_file("p", &(runner("") + &target("heph-e2e-no-such-tool", "")));
    let matcher = Matcher::Addr(parse_addr("//p:t")?);
    let run = run_json(&ws.engine, &matcher, &["--json"], None).await;
    let hints = run.entry("//p:t")["hints"].clone();
    assert_eq!(hints.as_array().map(Vec::len), Some(1), "{hints}");
    let hint = hints[0]["text"].as_str().unwrap_or_default();
    let start = "for a missing variable, name it in the runner's runtime_pass_env";
    assert!(hint.starts_with(start), "{hint}");
    assert!(hint.contains("add it to packages in devenv.nix"), "{hint}");
    for text in [&run.boxes, &run.report] {
        // The box breaks a long line.
        let words: Vec<_> = text.split_whitespace().collect();
        assert_eq!(words.join(" ").matches(hint).count(), 1, "{text}");
    }
    Ok(())
}
