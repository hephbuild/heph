#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! The `oci.runner` driver against a **real** docker daemon.
//!
//! What only a real daemon can answer: that `docker image inspect --format
//! {{.Id}}` returns what the driver parses, and — the point of the whole driver
//! — that the fingerprint is the image's *content* digest rather than the tag it
//! was asked about. A tag is a moving pointer; if the fingerprint tracked the
//! tag, retagging would leave every consumer serving artifacts built in an
//! image that no longer exists under that name.
//!
//! Skips (does not fail) when there is no usable daemon. Note the existing
//! `oci_docker.rs` gates on `docker buildx`, which passes on a host whose daemon
//! is down; this gate asks the daemon a question instead.
//!
//! # Running a target in the container
//!
//! This used to be impossible to test. The plugin emitted a `session` config,
//! which works by launching `heph __runner-agent` *inside* the environment — so
//! the container needed heph's own binary, and on macOS, where much of this is
//! developed, that binary is Darwin while the image is Linux. The suite carried
//! an honest gap instead.
//!
//! Now the plugin implements the runner itself and enters the container with
//! `docker exec`, which needs nothing of heph inside the image. So the test
//! that could never pass is here, and it runs anywhere a daemon does.

use crate::common;

use hplugin_oci::pluginoci;
use htestkit::WorkspaceBuilder;
use std::process::Command;
use std::sync::OnceLock;

/// A daemon that answers, not merely a `docker` on PATH.
///
/// `docker version --format {{.Server.Version}}` is the direct question: the
/// client always answers, the *server* field only fills in when a daemon is
/// reachable. Deliberately not a string match on an error message — the first
/// version of this gate looked for "cannot connect", OrbStack says "if the
/// daemon is running", and the gate passed on a host with no daemon at all.
/// Every test then ran and one of them passed for the wrong reason.
///
/// Deliberately not `docker info` either: it walks every configured builder, so
/// one stale context makes it hang — the reason the sibling suite avoids it.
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

/// A fixture image under a tag no other test uses, untagged when the test ends
/// — passed, failed or panicked.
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
    /// The marker image: a real base (the runner needs a shell to hold the
    /// container open) plus `/etc/heph-e2e-marker`, a file that exists nowhere
    /// else, so "did this run inside?" has an unambiguous answer. `None` when
    /// it could not be built.
    pub(super) fn marker(test: &str) -> Option<Self> {
        Self::build(
            test,
            "FROM debian:stable-slim\nRUN echo in-the-container > /etc/heph-e2e-marker\n",
        )
    }

    /// A trivial image from `FROM scratch`, so nothing is pulled, with `label`
    /// as a label so two images can be given genuinely different content.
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
    WorkspaceBuilder::new()
        .expect("workspace tempdir")
        .with_provider(|init| {
            Box::new(heph::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                std::sync::Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(
            heph::pluginexec::Driver::new_bash().with_host_path(),
        ))
        // The runner is what the cdylib hands the host through `NamedRunner`;
        // an in-process harness puts it in the plugin's parts directly.
        .with_plugin("oci", |init| {
            let mut parts = heph::engine::PluginParts::default().with_managed_driver(Box::new(
                pluginoci::runner::Driver::new(init.home.to_path_buf()),
            ));
            parts
                .runners
                .push(std::sync::Arc::new(pluginoci::exec_runner::OciRunner::new()));
            Ok(parts)
        })
        .build()
        .expect("build workspace")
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

/// The container mounts heph's resolved home — the one the engine hands the
/// driver — even for a runner in a package named `sandbox`. The home used to be
/// derived by walking up the sandbox path to a component named `sandbox`, which
/// a package of that name answered first.
///
/// No daemon needed: `docker` is a stub that reports a digest.
#[cfg(unix)]
#[tokio::test]
async fn the_mounted_home_is_the_resolved_one_even_in_a_package_named_sandbox() -> anyhow::Result<()>
{
    use std::os::unix::fs::PermissionsExt;
    let bin = tempfile::tempdir()?;
    let docker = bin.path().join("docker");
    std::fs::write(&docker, "#!/bin/sh\necho sha256:stub\n")?;
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755))?;

    let ws = WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(heph::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                std::sync::Arc::clone(&init.functions),
            ))
        })
        .with_plugin("oci", move |init| {
            Ok(
                heph::engine::PluginParts::default().with_managed_driver(Box::new(
                    pluginoci::runner::Driver::new(init.home.to_path_buf())
                        .with_docker_bin(docker.to_string_lossy().into_owned()),
                )),
            )
        })
        .build()?;
    ws.write_build_file(
        "sandbox/sandbox",
        r#"target(name = "runner", driver = "oci.runner", image = "img")"#,
    );
    let doc = common::artifact_string(&*ws.run("//sandbox/sandbox:runner").await?);
    let doc: serde_json::Value = serde_json::from_str(&doc)?;
    let mounts: Vec<&str> = doc["config"]["mounts"]
        .as_array()
        .map(|m| m.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let home = ws.engine.home.to_string_lossy().into_owned();
    assert!(
        mounts.contains(&home.as_str()),
        "the mounts must carry the resolved home {home}; got {mounts:?}"
    );
    Ok(())
}

/// A workspace whose `docker` is a stub: it records its argv to `calls.log` and
/// answers `image inspect` with whatever `digest` holds, beside it in `bin`.
#[cfg(unix)]
fn stub_docker_workspace(bin: &std::path::Path) -> anyhow::Result<htestkit::Workspace> {
    let docker = bin.join("docker");
    let dir = bin.to_string_lossy();
    hcore::fsutil::write_executable(
        &docker,
        format!("#!/bin/sh\necho \"$@\" >> '{dir}/calls.log'\ncat '{dir}/digest'\n").as_bytes(),
    )?;
    WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(heph::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                std::sync::Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(
            heph::pluginexec::Driver::new_bash().with_host_path(),
        ))
        .with_plugin("oci", move |init| {
            Ok(
                heph::engine::PluginParts::default().with_managed_driver(Box::new(
                    pluginoci::runner::Driver::new(init.home.to_path_buf())
                        .with_docker_bin(docker.to_string_lossy().into_owned()),
                )),
            )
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

/// A ref the daemon does not hold names the ref, the `image` target that wrote
/// it, and what that target must do — not the advice for a literal ref.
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
/// Asserted against what `docker image inspect` reports rather than against a
/// hardcoded value: the point is that the driver reads the *real* digest, and a
/// test with its own copy of the answer would not notice the driver inventing
/// one.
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

/// The container is named **by digest**, not by the tag it was configured with
/// — so the container that runs the build is the one the fingerprint describes,
/// even if the tag moves mid-build.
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
/// This is the assertion that would fail if the driver recorded the tag: both
/// runners would emit identical bytes while describing different containers.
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

/// **The reason this is a runner and not a `session` config.** The old form
/// launched `heph __runner-agent` inside the container, so heph's own binary
/// had to be mounted in and runnable there — which on a macOS host it is not,
/// the binary being Darwin and the image Linux. `docker exec` needs nothing of
/// heph inside the image, and this asserts the mount does not come back.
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

/// **The whole point: a target runs inside the container.**
///
/// Not the emitted config — the actual execution. The command asserts on
/// something only true *inside* the image: `/etc/heph-e2e-marker` is written by
/// the fixture's Dockerfile and exists on no host. A target that quietly ran
/// locally fails here rather than passing.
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

/// A tool the target declares must be findable inside the container, and the
/// image's own directories must still be there behind it.
///
/// The regression this pins: a runner that carries the environment out of band
/// — `oci` turns it into `docker exec -e KEY=VALUE` and hands back the *docker
/// client's* environment — used to have the `PATH` prefix composed onto it
/// after `prepare`, i.e. onto the client. The target inside the container got
/// neither its declared tools nor heph's builtins, and silently: the container
/// fell back to the image's own tools, so a recipe kept working with a
/// different binary than its cache key names.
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

/// An image the daemon has never seen must fail by name, pointing at the
/// `oci.load` that would put it there — not fail somewhere later with a digest
/// nobody can explain.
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
