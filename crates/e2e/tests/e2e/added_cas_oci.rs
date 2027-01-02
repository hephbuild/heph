//! The docker CLI gets the CAs added to this machine. A stand-in for `docker` writes
//! down the CA file that it was given, and its arguments.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::added_cas::{Beside, CA_1, builder, mark};
use super::added_cas_client::machine;
use heph::engine::PluginParts;
use hexecrunner::machine::settings::{MachineConfig, Mode};
use hplugin_oci::pluginoci;
use htestkit::{WorkspaceBuilder, artifact_string};
use std::path::Path;

/// It adds to `calls`, beside the script, what it got and then its arguments.
fn docker() -> String {
    format!(
        r#"#!/bin/sh
got=none
if [ -n "${{SSL_CERT_FILE:-}}" ]; then
  got=other
  while read -r line; do [ "$line" != "{}" ] || got=bundle; done < "$SSL_CERT_FILE"
fi
echo "$got $*" >> "${{0%/*}}/calls"
case "$*" in
  "image inspect"*) echo sha256:feedface; exit 0 ;;
  "buildx inspect"*) echo "Platforms: linux/amd64"; exit 0 ;;
esac
while [ $# -gt 0 ]; do
  case "$1" in
    --metadata-file) printf '{{"containerimage.digest":"sha256:cafebabe"}}' > "$2" ;;
    --output) echo image > "${{2#*dest=}}" ;;
  esac
  shift
done
"#,
        mark(CA_1)
    )
}

fn with_oci(machine: MachineConfig, docker: &Path) -> anyhow::Result<WorkspaceBuilder> {
    let docker = docker.display().to_string();
    Ok(builder(machine)?.with_plugin("oci", move |init| {
        let build = pluginoci::docker_build::Driver::with_binary(docker.clone());
        let platform = pluginoci::platform::Driver::with_binary(docker.clone());
        let runner = pluginoci::runner::Driver::new().with_docker_bin(docker);
        Ok(PluginParts::default()
            .with_provider(Box::new(pluginoci::platform::Provider::new(&init.name)))
            .with_managed_driver(Box::new(build))
            .with_managed_driver(Box::new(platform))
            .with_managed_driver(Box::new(runner)))
    }))
}

const BUILD: &str = r#"
target(name = "dockerfile", driver = "bash", run = "echo FROM scratch > $OUT", out = "Dockerfile")
target(name = "image", driver = "oci.docker_build", context = [":dockerfile"], build_args = {"A": "b"})
target(name = "runner", driver = "oci.runner", image = "an:image")
"#;

/// The bundle has another path on each machine. As a build argument or a label it
/// would be in the image, so the same key would stand for different images.
#[tokio::test(flavor = "multi_thread")]
async fn docker_gets_the_added_cas_and_no_argument_or_key_has_them() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let bin = dir.path().join("docker");
    hcore::fsutil::write_executable(&bin, docker().as_bytes())?;
    let calls = || std::fs::read_to_string(dir.path().join("calls"));
    let on = machine(&[CA_1])?;
    let off = MachineConfig {
        mode: Mode::Off,
        ..on.clone()
    };
    let ws = with_oci(on, &bin)?.build()?;
    ws.write_build_file("p", BUILD);
    ws.run("//p:image").await?;
    let runner = artifact_string(&*ws.run("//p:runner").await?);
    let first = calls()?;

    let lines: Vec<_> = first.lines().collect();
    assert_eq!(lines.len(), 3, "{first}");
    let commands = ["buildx inspect", "buildx build", "image inspect"];
    for (call, command) in lines.iter().zip(commands) {
        assert!(call.starts_with(&format!("bundle {command}")), "{call}");
        assert!(
            !call.contains("/machine/") && !call.contains("CERT"),
            "{call}"
        );
    }
    let build = lines[1];
    let args = "--build-arg SRC=p/Dockerfile --build-arg A=b";
    assert!(build.contains(args), "{build}");
    assert_eq!(build.matches("--build-arg").count(), 2, "{build}");
    assert!(!build.contains("--label"), "{build}");

    // A heph that adds no CAs has the same keys: the image is a cache hit. The runner
    // is never cached, so it must write the same file.
    let engine = with_oci(off, &bin)?.build_beside(&ws)?;
    let again = Beside { engine };
    again.show("//p:image").await?;
    assert_eq!(calls()?, first, "not a cache hit");
    assert_eq!(again.show("//p:runner").await?, runner);
    Ok(())
}
