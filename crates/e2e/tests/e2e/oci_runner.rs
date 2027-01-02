#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! The `oci.runner` driver against a **real** docker daemon.
//!
//! Only a real daemon can show two things. `docker image inspect --format
//! {{.Id}}` returns what the driver parses. The fingerprint is the image's
//! *content* digest, and not the tag that the driver asked about. A tag can move
//! to another image: a fingerprint of the tag would let every consumer serve
//! artifacts that were built in the old image.
//!
//! The tests skip (do not fail) when there is no usable daemon. `oci_docker.rs`
//! checks for `docker buildx`, which passes on a host whose daemon is down. The
//! check here asks the daemon a question instead.
//!
//! # Running a target in the container
//!
//! The plugin implements the runner itself and enters the container with
//! `docker exec`, which needs nothing of heph inside the image. So a target can
//! run in a Linux image from a macOS host, and these tests run anywhere a
//! daemon does.

use super::added_cas::{CA_1, CA_2};
use super::added_cas_client::machine;
use crate::common;

use hexecrunner::machine::settings::MachineConfig;
use hexecrunner::machine::table::MAIN_CA_VAR;
use hexecrunner::machine::variables::CaVars;
use hplugin_oci::pluginoci;
use htestkit::WorkspaceBuilder;
use std::process::Command;
use std::sync::OnceLock;

/// A daemon that answers, not merely a `docker` on PATH.
///
/// This runs `docker version --format {{.Server.Version}}`. The client always
/// answers, but the *server* field is filled only when a daemon is reachable.
///
/// Do not match on the text of an error message: it differs between docker
/// implementations. Docker says "cannot connect" and OrbStack says "if the
/// daemon is running", so such a check can pass on a host with no daemon.
///
/// Do not use `docker info` either: it visits every configured builder, so one
/// stale context makes it hang.
pub(super) fn docker_ready() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        let Ok(out) = Command::new("docker")
            .args(["version", "--format", "{{.Server.Version}}"])
            .output()
        else {
            return false;
        };
        out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty()
    })
}

macro_rules! skip_unless_docker {
    () => {
        if !docker_ready() {
            eprintln!("skipping: no docker daemon is answering on this host");
            return Ok(());
        }
    };
}

/// A fixture image under a tag that no other test uses. The tag is removed when
/// the test ends, also when it fails or panics.
///
/// Tests run as concurrent processes against one daemon, so a tag two tests
/// build has two writers. The runner resolves its tag to an image id, and the
/// consumer later runs that id. When another test's build moves the tag in
/// between, the id the first test is about to run can be gone, and its `docker
/// run` fails with `No such image: sha256:…`. A tag carrying the test's name and
/// the process id has one writer.
///
/// Removed by tag, never by id: identical Dockerfiles build one image, so
/// another test's tag can name the same id, and it keeps its image.
pub(super) struct FixtureImage {
    tag: String,
}

impl FixtureImage {
    /// The marker image: a real base plus `/etc/heph-e2e-marker`. The runner
    /// needs the base's shell to hold the container open. The marker file exists
    /// nowhere else, so a command that finds it ran inside the container.
    /// `None` when the image could not be built.
    pub(super) fn marker(test: &str) -> Option<Self> {
        Self::build(
            test,
            "FROM debian:stable-slim\nRUN echo in-the-container > /etc/heph-e2e-marker\n",
        )
    }

    /// A trivial image from `FROM scratch`, so nothing is pulled, with `label`
    /// as a label so that two images can have different content.
    fn scratch(test: &str, label: &str) -> Option<Self> {
        Self::build(test, &format!("FROM scratch\nLABEL heph.e2e={label}\n"))
    }

    fn build(test: &str, dockerfile: &str) -> Option<Self> {
        let dir = tempfile::tempdir().ok()?;
        std::fs::write(dir.path().join("Dockerfile"), dockerfile).ok()?;
        // The guard exists before the build, so a build that tagged and then
        // failed is cleaned up too.
        let image = FixtureImage {
            tag: format!("heph-e2e-oci-runner:{test}-{}", std::process::id()),
        };
        Command::new("docker")
            .args(["build", "-t", &image.tag, "."])
            .current_dir(dir.path())
            .output()
            .is_ok_and(|o| o.status.success())
            .then_some(image)
    }

    pub(super) fn tag(&self) -> &str {
        &self.tag
    }
}

impl Drop for FixtureImage {
    fn drop(&mut self) {
        // `-f` on a tag removes only the tag when another name holds the image,
        // and still untags it when a container left behind uses it.
        drop(
            Command::new("docker")
                .args(["rmi", "-f", &self.tag])
                .output(),
        );
    }
}

/// The digest docker itself reports, to compare the driver's answer against.
fn image_id(tag: &str) -> Option<String> {
    let out = Command::new("docker")
        .args(["image", "inspect", "--format", "{{.Id}}", tag])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn workspace() -> htestkit::Workspace {
    workspace_on(MachineConfig::default()).expect("build workspace")
}

/// The CA variable that the config of these workspaces adds.
const ADDED_VAR: &str = "CURL_CA_BUNDLE";

/// A builder for a heph on `machine`, whose config names [`ADDED_VAR`].
fn builder_on(machine: MachineConfig) -> anyhow::Result<WorkspaceBuilder> {
    super::added_cas::builder_with(machine, CaVars::new([ADDED_VAR.to_string()]))
}

/// A workspace whose heph is on `machine`.
fn workspace_on(machine: MachineConfig) -> anyhow::Result<htestkit::Workspace> {
    builder_on(machine)?
        // The runner is what the cdylib hands the host through `NamedRunner`;
        // an in-process harness puts it in the plugin's parts directly.
        .with_plugin("oci", |init| {
            let mut parts = heph::engine::PluginParts::default()
                .with_managed_driver(Box::new(pluginoci::runner::Driver::new()));
            let runner = pluginoci::exec_runner::OciRunner::new(&*init.home);
            parts.runners.push(std::sync::Arc::new(runner));
            Ok(parts)
        })
        .build()
}

fn write_runner(ws: &htestkit::Workspace, image: &str) {
    ws.write_build_file(
        "svc",
        &format!(
            r#"
target(
    name = "runner",
    driver = "oci.runner",
    image = "{image}",
)
"#
        ),
    );
}

/// The container mounts the workspace's root and heph's home, though the
/// `runner.json` names neither: the engine tells the runner both at run. The
/// package is named `sandbox`, as a directory of the home is.
///
/// No daemon needed: `docker` is a stub that reports a digest.
#[cfg(unix)]
#[tokio::test]
async fn the_container_mounts_the_root_and_the_home_that_runner_json_does_not_name()
-> anyhow::Result<()> {
    let bin = tempfile::tempdir()?;
    std::fs::write(bin.path().join("digest"), "sha256:one\n")?;
    let ws = stub_docker_workspace(bin.path())?;
    ws.write_build_file(
        "sandbox/sandbox",
        r#"
target(name = "runner", driver = "oci.runner", image = "img")
target(name = "user", driver = "bash", run = "true", runner = ":runner")
"#,
    );
    let doc = common::artifact_string(&*ws.run("//sandbox/sandbox:runner").await?);
    let root = ws.dir.path().to_string_lossy().into_owned();
    let home = ws.engine.home.to_string_lossy().into_owned();
    for place in [&root, &home] {
        assert!(!doc.contains(place), "{place} is in {doc}");
    }

    ws.run("//sandbox/sandbox:user").await?;
    let calls = std::fs::read_to_string(bin.path().join("calls.log"))?;
    let started: Vec<&str> = calls.lines().filter(|c| c.starts_with("run ")).collect();
    let [started] = started.as_slice() else {
        panic!("one container: {calls}");
    };
    for place in [&root, &home] {
        let mount = format!("-v {place}:{place} ");
        assert!(started.contains(&mount), "{mount} is not in {started}");
    }
    Ok(())
}

/// A workspace whose `docker` is a stub: it records its argv to `calls.log` and
/// answers every call with whatever `digest` holds, beside it in `bin`.
#[cfg(unix)]
fn stub_docker_workspace(bin: &std::path::Path) -> anyhow::Result<htestkit::Workspace> {
    let answer = format!("cat '{}/digest'\n", bin.display());
    stub_docker_workspace_with(bin, &answer, MachineConfig::default())
}

/// [`stub_docker_workspace`] on `machine`, whose `docker` answers with the
/// shell script `answer`.
fn stub_docker_workspace_with(
    bin: &std::path::Path,
    answer: &str,
    machine: MachineConfig,
) -> anyhow::Result<htestkit::Workspace> {
    let docker = bin.join("docker");
    let dir = bin.to_string_lossy();
    hcore::fsutil::write_executable(
        &docker,
        format!("#!/bin/sh\necho \"$@\" >> '{dir}/calls.log'\n{answer}").as_bytes(),
    )?;
    builder_on(machine)?
        .with_plugin("oci", move |init| {
            let docker = docker.to_string_lossy().into_owned();
            let mut parts = heph::engine::PluginParts::default().with_managed_driver(Box::new(
                pluginoci::runner::Driver::new().with_docker_bin(docker),
            ));
            let runner = pluginoci::exec_runner::OciRunner::new(&*init.home);
            parts.runners.push(std::sync::Arc::new(runner));
            Ok(parts)
        })
        .build()
}

/// `image` may name the target that loaded the image: the runner inspects the
/// ref that target wrote, so the BUILD file states the ref once, on the load.
///
/// The load is a bash stand-in writing a fixed ref, as `oci.load` with a fixed
/// `tag` does. No daemon needed.
#[cfg(unix)]
#[tokio::test]
async fn image_can_name_the_target_that_loaded_it() -> anyhow::Result<()> {
    let bin = tempfile::tempdir()?;
    std::fs::write(bin.path().join("digest"), "sha256:one\n")?;
    let ws = stub_docker_workspace(bin.path())?;
    ws.write_build_file(
        "svc",
        r#"
target(name = "load", driver = "bash", run = "printf 'app:dev' > $OUT", out = "load.ref")
target(name = "runner", driver = "oci.runner", image = ":load")
"#,
    );

    let doc = common::artifact_string(&*ws.run("//svc:runner").await?);
    assert!(doc.contains("oci:sha256:one"), "{doc}");
    let calls = std::fs::read_to_string(bin.path().join("calls.log"))?;
    assert_eq!(
        calls.trim(),
        "image inspect --format {{.Id}} app:dev",
        "the runner must inspect the ref the load target wrote"
    );
    Ok(())
}

/// **Why a target `image` re-resolves on every build.** A load with a fixed
/// `tag` writes the same ref whichever image it loaded, so nothing in the
/// runner's inputs moves when the image does. The runner must still see the
/// new digest, or every consumer keeps its cache entries from the old image.
#[cfg(unix)]
#[tokio::test]
async fn a_reload_under_a_fixed_tag_moves_the_fingerprint() -> anyhow::Result<()> {
    reload_moves_the_fingerprint(
        r#"target(name = "runner", driver = "oci.runner", image = ":load")"#,
    )
    .await
}

/// The same reload, with `image` given as the ref. Nothing in the runner's key
/// moves when the daemon retags it, so a cached runner would keep serving the
/// old digest: this form is not cached either.
#[cfg(unix)]
#[tokio::test]
async fn a_reload_under_a_fixed_tag_moves_a_reference_runners_fingerprint() -> anyhow::Result<()> {
    reload_moves_the_fingerprint(
        r#"target(name = "runner", driver = "oci.runner", image = "app:dev")"#,
    )
    .await
}

/// Builds `//svc:runner` (declared by `runner`, beside a load writing the fixed
/// ref `app:dev`), swaps the image the daemon holds under that ref, and builds
/// it again: the second build must inspect again and see the new digest.
#[cfg(unix)]
async fn reload_moves_the_fingerprint(runner: &str) -> anyhow::Result<()> {
    let bin = tempfile::tempdir()?;
    std::fs::write(bin.path().join("digest"), "sha256:one\n")?;
    let ws = stub_docker_workspace(bin.path())?;
    ws.write_build_file(
        "svc",
        &format!(
            "target(name = \"load\", driver = \"bash\", run = \"printf 'app:dev' > $OUT\", \
             out = \"load.ref\")\n{runner}\n"
        ),
    );
    let before = common::artifact_string(&*ws.run("//svc:runner").await?);

    // The daemon now holds a different image under the same tag.
    std::fs::write(bin.path().join("digest"), "sha256:two\n")?;
    let after = common::artifact_string(&*ws.run("//svc:runner").await?);

    assert!(before.contains("oci:sha256:one"), "{before}");
    assert!(
        after.contains("oci:sha256:two"),
        "the runner must re-resolve the digest behind an unchanged ref; got {after}"
    );
    let calls = std::fs::read_to_string(bin.path().join("calls.log"))?;
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        ["image inspect --format {{.Id}} app:dev"; 2],
        "each build must ask docker once"
    );
    Ok(())
}

/// A target whose output is not a ref (here, two lines) fails naming what
/// `image` expects, before docker is asked anything.
#[cfg(unix)]
#[tokio::test]
async fn an_image_target_that_wrote_no_ref_is_refused() -> anyhow::Result<()> {
    image_target_is_refused(
        r#"target(name = "load", driver = "bash", run = "printf 'a:1\nb:2\n' > $OUT", out = "load.ref")"#,
    )
    .await
}

/// For a ref the daemon does not hold, the error names the ref, the `image`
/// target that wrote it, and what that target must do. It does not give the
/// advice for a literal ref.
#[cfg(unix)]
#[tokio::test]
async fn an_absent_target_image_names_the_target() -> anyhow::Result<()> {
    let bin = tempfile::tempdir()?;
    // No `digest` file: the stub's `cat` fails, as `docker image inspect` does
    // for an image the daemon does not hold.
    let ws = stub_docker_workspace(bin.path())?;
    ws.write_build_file(
        "svc",
        r#"
target(name = "load", driver = "bash", run = "printf 'app:dev' > $OUT", out = "load.ref")
target(name = "runner", driver = "oci.runner", image = ":load")
"#,
    );

    let err = match ws.run("//svc:runner").await {
        Ok(_) => panic!("an image the daemon does not have must fail the build"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("\"app:dev\", the ref the `image` target //svc:load wrote"),
        "{err}"
    );
    assert!(err.contains("oci.load"), "{err}");
    assert!(!err.contains("as `image`"), "{err}");
    Ok(())
}

/// A target with two outputs has no one ref to read: refused, not guessed.
#[cfg(unix)]
#[tokio::test]
async fn an_image_target_with_two_outputs_is_refused() -> anyhow::Result<()> {
    image_target_is_refused(
        r#"target(name = "load", driver = "bash", run = "printf 'app:dev' > a.ref; printf 'app:dev' > b.ref", out = ["a.ref", "b.ref"])"#,
    )
    .await
}

/// A target with no output wrote no ref at all.
#[cfg(unix)]
#[tokio::test]
async fn an_image_target_with_no_output_is_refused() -> anyhow::Result<()> {
    image_target_is_refused(r#"target(name = "load", driver = "bash", run = "true")"#).await
}

/// Building `//svc:runner` with `image = ":load"` beside `load` fails naming
/// what `image` expects and the target it named, before docker is asked.
#[cfg(unix)]
async fn image_target_is_refused(load: &str) -> anyhow::Result<()> {
    let bin = tempfile::tempdir()?;
    std::fs::write(bin.path().join("digest"), "sha256:one\n")?;
    let ws = stub_docker_workspace(bin.path())?;
    ws.write_build_file(
        "svc",
        &format!("{load}\ntarget(name = \"runner\", driver = \"oci.runner\", image = \":load\")\n"),
    );

    let Err(err) = ws.run("//svc:runner").await else {
        anyhow::bail!("an `image` target that wrote no one ref must fail the runner");
    };
    let err = format!("{err:#}");
    assert!(err.contains("oci.load"), "{err}");
    assert!(err.contains("//svc:load"), "{err}");
    assert!(
        !bin.path().join("calls.log").exists(),
        "docker must not be asked about a guessed ref"
    );
    Ok(())
}

/// The fingerprint is the image's content digest, taken from the daemon.
///
/// The test compares with what `docker image inspect` reports, and not with a
/// hardcoded value, to prove that the driver reads the *real* digest.
#[tokio::test]
async fn the_fingerprint_is_the_image_digest() -> anyhow::Result<()> {
    skip_unless_docker!();
    let Some(image) = FixtureImage::scratch("fingerprint", "one") else {
        eprintln!("skipping: could not build the fixture image");
        return Ok(());
    };
    let Some(digest) = image_id(image.tag()) else {
        eprintln!("skipping: docker did not report a digest for the fixture image");
        return Ok(());
    };

    let ws = workspace();
    write_runner(&ws, image.tag());
    let doc = common::artifact_string(&*ws.run("//svc:runner").await?);

    assert!(
        doc.contains(&format!("oci:{digest}")),
        "the fingerprint must be the digest docker reports ({digest}); got {doc}"
    );
    assert!(
        doc.contains("\"runner\": \"oci\""),
        "this plugin implements its own runner rather than naming a builtin — a container's \
         lifecycle is one no builtin expresses; got {doc}"
    );
    Ok(())
}

/// The config names the image **by digest**, not by the tag it was configured
/// with. So the container that runs the build is the one that the fingerprint
/// describes, even if the tag moves during the build.
#[tokio::test]
async fn the_config_uses_the_digest_not_the_tag() -> anyhow::Result<()> {
    skip_unless_docker!();
    let Some(image) = FixtureImage::scratch("config-digest", "one") else {
        eprintln!("skipping: could not build the fixture image");
        return Ok(());
    };
    let Some(digest) = image_id(image.tag()) else {
        eprintln!("skipping: docker did not report a digest");
        return Ok(());
    };

    let ws = workspace();
    write_runner(&ws, image.tag());
    let doc = common::artifact_string(&*ws.run("//svc:runner").await?);

    let config = doc
        .split_once("\"config\"")
        .map(|(_, rest)| rest)
        .unwrap_or_default();
    assert!(
        config.contains(&digest),
        "the config must name the digest; got {doc}"
    );
    assert!(
        !config.contains(image.tag()),
        "the config must not name the tag — it can move under the build; got {doc}"
    );
    Ok(())
}

/// **The reason the digest is resolved at all.** Two images with different
/// content must produce different runner output, so their consumers do not
/// share a cache entry.
///
/// The two tags differ too, so this does not prove that the driver ignores the
/// tag. `a_reload_under_a_fixed_tag_moves_the_fingerprint` proves that.
#[tokio::test]
async fn two_images_produce_two_fingerprints() -> anyhow::Result<()> {
    skip_unless_docker!();
    let (Some(one), Some(two)) = (
        FixtureImage::scratch("two-images-one", "one"),
        FixtureImage::scratch("two-images-two", "two"),
    ) else {
        eprintln!("skipping: could not build the fixture images");
        return Ok(());
    };
    let (Some(a), Some(b)) = (image_id(one.tag()), image_id(two.tag())) else {
        eprintln!("skipping: docker did not report both digests");
        return Ok(());
    };
    if a == b {
        eprintln!("skipping: the two fixture images are byte-identical on this daemon");
        return Ok(());
    }

    let ws_a = workspace();
    write_runner(&ws_a, one.tag());
    let doc_a = common::artifact_string(&*ws_a.run("//svc:runner").await?);

    let ws_b = workspace();
    write_runner(&ws_b, two.tag());
    let doc_b = common::artifact_string(&*ws_b.run("//svc:runner").await?);

    assert_ne!(
        doc_a, doc_b,
        "two different images must not emit identical runner output, or their consumers \
         would share a cache entry across containers"
    );
    Ok(())
}

/// **The reason this is a runner and not a `session` config.** A `session`
/// config launches `heph __runner-agent` inside the container, so heph's own
/// binary must be mounted there and must run there. From a macOS host it cannot
/// run: the binary is for Darwin and the image is Linux. `docker exec` needs
/// nothing of heph inside the image, so the config must not mount the binary.
#[tokio::test]
async fn the_container_does_not_need_the_heph_binary() -> anyhow::Result<()> {
    skip_unless_docker!();
    let Some(image) = FixtureImage::scratch("no-heph-binary", "one") else {
        eprintln!("skipping: could not build the fixture image");
        return Ok(());
    };
    let ws = workspace();
    write_runner(&ws, image.tag());
    let doc = common::artifact_string(&*ws.run("//svc:runner").await?);

    let heph = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "heph".to_string());
    assert!(
        !doc.contains(&heph),
        "the container config must not mount the heph binary; got {doc}"
    );
    Ok(())
}

/// **A target runs inside the container.**
///
/// This checks the execution, not the emitted config. The command reads
/// `/etc/heph-e2e-marker`, which the fixture's Dockerfile writes and which
/// exists on no host. So a target that silently runs on the host fails here.
#[tokio::test]
async fn a_target_runs_inside_the_container() -> anyhow::Result<()> {
    skip_unless_docker!();
    let Some(image) = FixtureImage::marker("runs-inside") else {
        eprintln!("skipping: could not build the fixture image");
        return Ok(());
    };

    let ws = workspace();
    ws.write_build_file(
        "svc",
        &format!(
            r#"
target(
    name = "runner",
    driver = "oci.runner",
    image = "{image}",
)
target(
    name = "inside",
    driver = "bash",
    runner = ":runner",
    run = "cat /etc/heph-e2e-marker > $OUT",
    out = "where.txt",
)
"#,
            image = image.tag(),
        ),
    );

    let got = common::artifact_string(&*ws.run("//svc:inside").await?);
    assert!(
        got.contains("in-the-container"),
        "the target must have run inside the image, which is the only place that marker \
         exists; got {got:?}"
    );
    Ok(())
}

/// A line of the only certificate in `pem`. No other certificate has it.
fn line_of(pem: &str) -> &str {
    pem.lines().nth(4).expect("a certificate")
}

/// What a target in a container checks: each variable names one file, which has the
/// certificates `cas`.
fn checks_bundle(cas: &[&str]) -> String {
    let has = cas.iter().map(|ca| {
        let line = line_of(ca);
        format!(" && grep -qF '{line}' \"$SSL_CERT_FILE\"")
    });
    let has: String = has.collect();
    format!(r#"[ "${ADDED_VAR}" = "$SSL_CERT_FILE" ]{has}"#)
}

/// A target in a container gets the CAs added to this machine and those of the
/// image, in one file that it can read. This holds for an image that sets a CA
/// variable itself, and for a container that runs as another user.
///
/// The targets write no output, because another user cannot write to the sandbox on
/// Linux.
#[tokio::test]
async fn a_target_in_a_container_gets_the_cas_of_this_machine_and_of_the_image()
-> anyhow::Result<()> {
    skip_unless_docker!();
    let of_image = tls_testkit::Interceptor::start()?.ca_pem().to_string();
    let of_variable = tls_testkit::Interceptor::start()?.ca_pem().to_string();
    let escaped = |pem: &str| pem.trim().replace('\n', "\\n");
    let (bundle, named) = (escaped(&of_image), escaped(&of_variable));
    // The path that heph reads is a link, as on many distributions. Only the variable
    // leads to the other file.
    let dockerfile = format!(
        "FROM debian:stable-slim\n\
         RUN mkdir -p /etc/ssl/certs && printf '{bundle}\\n' > /opt/own.pem \
         && ln -sf /opt/own.pem /etc/ssl/certs/ca-certificates.crt \
         && printf '{named}\\n' > /opt/named.pem\n\
         ENV {ADDED_VAR}=/opt/own.pem SSL_CERT_FILE=/opt/named.pem\n"
    );
    let Some(image) = FixtureImage::build("cas", &dockerfile) else {
        eprintln!("skipping: could not build the fixture image");
        return Ok(());
    };
    for run_args in ["[]", r#"["--user", "4321:4321"]"#] {
        let ws = workspace_on(machine(&[CA_1])?)?;
        // The other user has to reach the sandbox, and a temporary directory is
        // private.
        std::fs::set_permissions(
            ws.dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )?;
        ws.write_build_file(
            "svc",
            &format!(
                r#"
target(name = "runner", driver = "oci.runner", image = "{}", run_args = {run_args})
target(name = "inside", driver = "bash", runner = ":runner", run = '''{}''')
"#,
                image.tag(),
                checks_bundle(&[CA_1, CA_2, &of_image, &of_variable]),
            ),
        );
        let ran = ws.run("//svc:inside").await;
        ran.map_err(|e| e.context(format!("run_args = {run_args}")))?;
    }
    Ok(())
}

/// The same with a `docker` that runs the commands of its containers on this
/// machine, without its CA variables, so it needs no daemon. The container is started once, and its command
/// gets the variables from `docker exec`. The docker client itself does not get
/// them.
#[tokio::test]
async fn docker_exec_carries_the_bundle_into_the_container() -> anyhow::Result<()> {
    if std::env::var_os("DOCKER_HOST").is_some() {
        eprintln!("skipping: heph would use the daemon that DOCKER_HOST names");
        return Ok(());
    }
    let of_image = tls_testkit::Interceptor::start()?.ca_pem().to_string();
    let bin = tempfile::tempdir()?;
    let dir = bin.path().to_string_lossy();
    std::fs::write(bin.path().join("ca.crt"), &of_image)?;
    let packed = Command::new("tar")
        .args(["-cf", "ca.tar", "ca.crt"])
        .current_dir(bin.path())
        .status()?;
    assert!(packed.success());
    let ws = stub_docker_workspace_with(
        bin.path(),
        &format!(
            "case \"$1\" in\n\
             image) echo sha256:one ;;\n\
             context) echo unix:///run/docker.sock ;;\n\
             run) echo cid ;;\n\
             inspect) echo sha256:one; echo PATH=/usr/bin:/bin ;;\n\
             cp) cat '{dir}/ca.tar' ;;\n\
             exec) shift\n\
               case \"$SSL_CERT_FILE\" in */machine/*) exit 9 ;; esac\n\
               unset {MAIN_CA_VAR} {ADDED_VAR}\n\
               while :; do case \"$1\" in\n\
                 -w) cd \"$2\"; shift 2 ;;\n\
                 -e) export \"$2\"; shift 2 ;;\n\
                 *) break ;;\n\
               esac; done\n\
               shift; exec \"$@\" ;;\n\
             esac\n"
        ),
        machine(&[CA_1])?,
    )?;
    let check = checks_bundle(&[CA_1, CA_2, &of_image]);
    ws.write_build_file(
        "svc",
        &format!(
            r#"
target(name = "runner", driver = "oci.runner", image = "img")
target(name = "one", driver = "bash", runner = ":runner", run = '''{check}''')
target(name = "two", driver = "bash", runner = ":runner", run = '''{check}''', deps = [":one"])
"#
        ),
    );
    ws.run("//svc:two").await?;
    let calls = std::fs::read_to_string(bin.path().join("calls.log"))?;
    let count = |start: &str| calls.lines().filter(|c| c.starts_with(start)).count();
    assert_eq!(count("run "), 1, "{calls}");
    assert_eq!(count("cp "), 1, "{calls}");
    Ok(())
}

/// A tool that the target declares is on the `PATH` inside the container, with
/// the image's own directories behind it.
///
/// The `oci` runner turns the target's environment into `docker exec -e
/// KEY=VALUE`, and returns the environment of the *docker client*. So the `PATH`
/// prefix must be added before `prepare`: added after it, the prefix goes to the
/// client. The target then gets neither its declared tools nor heph's builtins,
/// without an error. It uses the image's own tools, so a recipe can run with
/// another binary than the one its cache key names.
#[tokio::test]
async fn a_declared_tool_is_on_the_path_inside_the_container() -> anyhow::Result<()> {
    skip_unless_docker!();
    let Some(image) = FixtureImage::marker("declared-tool") else {
        eprintln!("skipping: could not build the fixture image");
        return Ok(());
    };

    let ws = workspace();
    ws.write_build_file(
        "svc",
        &format!(
            r#"
target(
    name = "runner",
    driver = "oci.runner",
    image = "{image}",
)
target(
    name = "tool",
    driver = "bash",
    run = "printf '#!/bin/sh\necho from-the-declared-tool\n' > $OUT && chmod +x $OUT",
    out = "heph-e2e-tool",
)
target(
    name = "inside",
    driver = "bash",
    runner = ":runner",
    tools = [":tool"],
    run = "{{ heph-e2e-tool; command -v cat; }} > $OUT",
    out = "where.txt",
)
"#,
            image = image.tag(),
        ),
    );

    let got = common::artifact_string(&*ws.run("//svc:inside").await?);
    assert!(
        got.contains("from-the-declared-tool"),
        "a declared tool must be on PATH inside the container; got {got:?}"
    );
    assert!(
        got.contains("/bin/cat"),
        "the image's own directories must still be on PATH behind the target's; got {got:?}"
    );
    Ok(())
}

/// For an image that the daemon does not hold, the error names the image and the
/// `oci.load` that would load it. Without this, the build fails later with a
/// digest that the user cannot relate to anything.
#[tokio::test]
async fn an_absent_image_is_diagnosable() -> anyhow::Result<()> {
    skip_unless_docker!();
    let ws = workspace();
    write_runner(&ws, "heph-e2e-definitely-absent:0");

    let err = match ws.run("//svc:runner").await {
        Ok(_) => panic!("an image the daemon does not have must fail the build"),
        Err(e) => format!("{e:#}"),
    };
    assert!(err.contains("heph-e2e-definitely-absent"), "{err}");
    assert!(
        err.contains("oci.load"),
        "must point at what puts the image in the daemon; got {err}"
    );
    Ok(())
}
