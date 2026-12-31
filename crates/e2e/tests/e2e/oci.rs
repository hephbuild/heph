#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! End-to-end coverage for the `oci_*` drivers against a fake `docker`.
//!
//! The unit tests in `plugin-oci` call `run()` directly. These go through the
//! real engine, so they also cover what a driver does not own:
//!
//! - The declared outputs are collected as artifacts that a downstream target
//!   can consume.
//! - An unchanged context is a cache hit and does not run `docker` again.
//! - A `context` dep from *another* package reaches the build.
//!
//! No daemon is needed: the drivers run a shell script that records its argv
//! and writes the files buildx would write.

use crate::common;

use hplugin_oci::pluginoci;
use htestkit::WorkspaceBuilder;
use std::path::PathBuf;

/// A fake `docker` that answers the builder probe and, on `buildx build`,
/// writes the metadata file and the output archive. Every invocation appends
/// its argv to `calls.log` next to the script, so a test can assert both what
/// the command looked like and how many times it ran.
const FAKE_DOCKER: &str = r#"#!/bin/sh
LOG="$(dirname "$0")/calls.log"
printf 'docker' >> "$LOG"
for a in "$@"; do printf ' %s' "$a" >> "$LOG"; done
printf '\n' >> "$LOG"

case "$2" in
  inspect) echo "Name: default"; echo "Platforms: linux/amd64, linux/arm64"; exit 0 ;;
esac

meta=""; dest=""; ctx=""
while [ $# -gt 0 ]; do
  case "$1" in
    --metadata-file) meta="$2" ;;
    --output) dest="${2#*dest=}" ;;
    *) ctx="$1" ;;
  esac
  shift
done
[ -n "$meta" ] && printf '{"containerimage.digest":"sha256:cafebabe"}' > "$meta"
# The archive stands in for the image: record what the build context contained,
# so a test can prove a dep was actually visible to the build.
[ -n "$dest" ] && (cd "$ctx" && find . -type f | sort) > "$dest"
exit 0
"#;

pub(crate) struct Fake {
    dir: tempfile::TempDir,
    pub(crate) bin: PathBuf,
}

impl Fake {
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("docker");
        // Not `fs::write` + `set_permissions`: tests run in parallel, and a
        // sibling test's fork between our create and our exec inherits a
        // writable fd to this file, so the exec fails with `ETXTBSY`.
        hcore::fsutil::write_executable(&bin, FAKE_DOCKER.as_bytes()).expect("write fake docker");
        Fake { dir, bin }
    }

    /// How many builder probes ran. The probe is a locally-cached target, so a
    /// warm run must not add to this.
    fn probes(&self) -> usize {
        self.calls()
            .iter()
            .filter(|c| c.contains("inspect"))
            .count()
    }

    /// How many `buildx build` invocations happened.
    fn builds(&self) -> usize {
        self.calls()
            .iter()
            .filter(|c| c.contains("buildx build"))
            .count()
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

/// A workspace whose `docker_build` driver shells out to `fake` instead of docker.
fn workspace_with_fake(fake: &Fake) -> htestkit::Workspace {
    let bin = fake.bin.to_string_lossy().into_owned();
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
        // `docker_build` without explicit `platforms` depends on
        // `//@heph/oci:platform`, so the graph resolves only when the probe's
        // provider and driver are registered.
        .with_plugin("oci", move |init| {
            Ok(heph::engine::PluginParts::default()
                .with_provider(Box::new(pluginoci::platform::Provider::new(&init.name)))
                .with_managed_driver(Box::new(pluginoci::docker_build::Driver::with_binary(
                    bin.clone(),
                )))
                .with_managed_driver(Box::new(pluginoci::platform::Driver::with_binary(bin))))
        })
        .build()
        .expect("build workspace")
}

/// The archive and the digest are real target outputs: a downstream `bash`
/// target can depend on either group and read the bytes.
#[tokio::test]
async fn test_docker_build_outputs_are_consumable_by_a_downstream_target() -> anyhow::Result<()> {
    let fake = Fake::new();
    let ws = workspace_with_fake(&fake);
    ws.write_build_file(
        "app",
        r#"
target(name = "srcs", driver = "bash", run = "echo hi > $OUT", out = "hi.txt")
target(
    name = "img",
    driver = "oci.docker_build",
    context = [":srcs", ":dockerfile"],
)
target(
    name = "dockerfile",
    driver = "bash",
    run = "echo 'FROM scratch' > $OUT",
    out = "Dockerfile",
)
target(
    name = "show",
    driver = "bash",
    run = "cat $SRC_DIGEST > $OUT",
    out = "out.txt",
    deps = {"digest": ["//app:img|digest"]},
)
"#,
    );

    let result = ws.run("//app:show").await?;
    assert_eq!(
        common::artifact_string(&result).trim(),
        "sha256:cafebabe",
        "the digest group must carry the built image's digest"
    );
    Ok(())
}

/// An unchanged context is a cache hit: the second run must not call the
/// builder again. The test counts the builder's calls to check it.
#[tokio::test]
async fn test_docker_build_unchanged_context_does_not_rebuild() -> anyhow::Result<()> {
    let fake = Fake::new();
    let ws = workspace_with_fake(&fake);
    ws.write_build_file(
        "app",
        r#"
target(
    name = "dockerfile",
    driver = "bash",
    run = "echo 'FROM scratch' > $OUT",
    out = "Dockerfile",
)
target(name = "img", driver = "oci.docker_build", context = [":dockerfile"])
"#,
    );

    ws.run("//app:img").await?;
    assert_eq!(fake.builds(), 1, "first run builds");

    ws.run("//app:img").await?;
    assert_eq!(
        fake.builds(),
        1,
        "an unchanged context must be a cache hit, not a second build"
    );
    Ok(())
}

/// The builder-platform probe is a locally-cached target, so it runs once and a
/// warm run reuses the answer. An uncached dep would execute on every
/// invocation, to produce the hashout that its consumer needs.
#[tokio::test]
async fn test_docker_build_probes_the_builder_once_across_runs() -> anyhow::Result<()> {
    let fake = Fake::new();
    let ws = workspace_with_fake(&fake);
    ws.write_build_file(
        "app",
        r#"
target(
    name = "dockerfile",
    driver = "bash",
    run = "echo 'FROM scratch' > $OUT",
    out = "Dockerfile",
)
target(name = "img", driver = "oci.docker_build", context = [":dockerfile"])
"#,
    );

    ws.run("//app:img").await?;
    assert_eq!(fake.probes(), 1, "the first run probes the builder");

    ws.run("//app:img").await?;
    assert_eq!(
        fake.probes(),
        1,
        "a warm run must reuse the cached platform, not re-probe"
    );
    Ok(())
}

/// A `context` dep from another package is visible to the build. The build
/// context is the sandbox workspace root, so the dep's workspace-relative path
/// is reachable. A context rooted at the package would leave the dep outside:
/// the Dockerfile's `COPY` would fail, although the dep moves the cache key.
#[tokio::test]
async fn test_docker_build_sees_a_context_dep_from_another_package() -> anyhow::Result<()> {
    let fake = Fake::new();
    let ws = workspace_with_fake(&fake);
    ws.write_build_file(
        "cmd/server",
        r#"
target(name = "bin", driver = "bash", run = "echo binary > $OUT", out = "server")
"#,
    );
    ws.write_build_file(
        "app",
        r#"
target(
    name = "dockerfile",
    driver = "bash",
    run = "echo 'FROM scratch' > $OUT",
    out = "Dockerfile",
)
target(
    name = "img",
    driver = "oci.docker_build",
    context = {"": [":dockerfile"], "bin": ["//cmd/server:bin"]},
)
"#,
    );

    let result = ws.run("//app:img").await?;
    // The fake writes the context listing into the archive, so the archive is a
    // record of what the build could actually see.
    let listing = common::artifact_string(&result);
    assert!(
        listing.contains("./cmd/server/server"),
        "the cross-package dep must be inside the build context, got: {listing}"
    );
    // Nothing that heph needs for itself is in the context. The builder-platform
    // probe is an ordinary dep: without an unpack root it would be written in the
    // context, and a `COPY . /app` would put it in the user's image. Then setting
    // `platforms` explicitly would change the contents of the image, with no
    // visible reason.
    assert!(
        !listing.contains("platform.txt"),
        "heph's own plumbing must stay out of the build context, got: {listing}"
    );
    // The image archive is written outside the context and moved in afterwards,
    // so the build never sees its own output. Otherwise a wildcard `COPY` would
    // copy the unfinished archive into the image.
    assert!(
        !listing.contains(".tar"),
        "the target's own output archive must not be in its build context, got: {listing}"
    );

    // The Dockerfile can find the dep without hardcoding the layout.
    let build = fake
        .calls()
        .into_iter()
        .find(|c| c.contains("buildx build"))
        .expect("a buildx build call");
    assert!(
        build.contains("--build-arg SRC_BIN=cmd/server/server"),
        "the group must be exported as a SRC_* build arg, got: {build}"
    );
    Ok(())
}

/// A `group` dep reaches the driver as one input artifact per file, all under
/// the same origin, but the file list is per origin. Reading that list once per
/// artifact names each of N files N times. At about 140 files, those N² entries
/// exceed the kernel's limit of 128 KiB for one argument, and docker fails to
/// start with `Argument list too long`.
#[tokio::test]
async fn test_docker_build_src_arg_names_each_file_of_a_group_once() -> anyhow::Result<()> {
    let fake = Fake::new();
    let ws = workspace_with_fake(&fake);
    ws.write_build_file(
        "app",
        r#"
target(name = "dockerfile", driver = "bash", run = "echo 'FROM scratch' > $OUT", out = "Dockerfile")
target(name = "a", driver = "bash", run = "echo a > $OUT", out = "a.txt")
target(name = "b", driver = "bash", run = "echo b > $OUT", out = "b.txt")
target(name = "c", driver = "bash", run = "echo c > $OUT", out = "c.txt")
target(name = "files", driver = "group", deps = [":a", ":b", ":c"])
target(
    name = "img",
    driver = "oci.docker_build",
    context = {"": [":dockerfile"], "files": [":files"]},
)
"#,
    );

    ws.run("//app:img").await?;
    let build = fake
        .calls()
        .into_iter()
        .find(|c| c.contains("buildx build"))
        .expect("a buildx build call");
    assert!(
        build.contains("--build-arg SRC_FILES=app/a.txt app/b.txt app/c.txt /"),
        "SRC_FILES must name each of the group's files exactly once, got: {build}"
    );
    Ok(())
}

/// With `dockerfile = ":target"` the generated Dockerfile is a dep, so it is
/// staged and hashed. It does not have to be in `context`, and the BUILD file
/// does not have to say where it is staged.
#[tokio::test]
async fn test_docker_build_takes_a_dockerfile_by_address() -> anyhow::Result<()> {
    let fake = Fake::new();
    let ws = workspace_with_fake(&fake);
    ws.write_build_file(
        "app",
        r#"
target(name = "srcs", driver = "bash", run = "echo hi > $OUT", out = "hi.txt")
target(
    name = "gen",
    driver = "bash",
    run = "printf 'FROM scratch\nCOPY app/hi.txt /hi.txt\n' > $OUT",
    out = "generated.Dockerfile",
)
target(
    name = "img",
    driver = "oci.docker_build",
    dockerfile = ":gen",
    context = [":srcs"],
)
"#,
    );

    ws.run("//app:img").await?;
    let build = fake
        .calls()
        .into_iter()
        .find(|c| c.contains("buildx build"))
        .expect("a buildx build call");
    assert!(
        build.contains("--file") && build.contains("generated.Dockerfile"),
        "the build must read the dep's Dockerfile, got: {build}"
    );

    Ok(())
}

/// Two variants of one binary go into one image. Both variants produce the same
/// workspace-relative path, so they collide when both are in `context`. The
/// usual BuildKit form, `COPY bin-${TARGETARCH}`, needs names that heph cannot
/// give them. So each platform's deps are staged under their own prefix.
#[tokio::test]
async fn test_docker_build_stages_context_per_platform() -> anyhow::Result<()> {
    let fake = Fake::new();
    let ws = workspace_with_fake(&fake);
    ws.write_build_file(
        "cmd/server",
        r#"
target(name = "amd", driver = "bash", run = "echo amd-binary > $OUT", out = "server")
target(name = "arm", driver = "bash", run = "echo arm-binary > $OUT", out = "server")
"#,
    );
    ws.write_build_file(
        "app",
        r#"
target(
    name = "dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch\nARG TARGETPLATFORM\nARG CTX_BY_PLATFORM\nARG SRC_BIN\nCOPY ${CTX_BY_PLATFORM}/${TARGETPLATFORM}/${SRC_BIN} /usr/bin/server\n' > $OUT",
    out = "Dockerfile",
)
target(
    name = "img",
    driver = "oci.docker_build",
    context = [":dockerfile"],
    platforms = ["linux/amd64", "linux/arm64"],
    context_by_platform = {
        "linux/amd64": {"bin": ["//cmd/server:amd"]},
        "linux/arm64": {"bin": ["//cmd/server:arm"]},
    },
)
"#,
    );

    let result = ws.run("//app:img").await?;
    // The fake writes the context listing into the archive, so it records what
    // the build could see: both variants, each at its own path.
    let listing = common::artifact_string(&result);
    for platform in ["linux/amd64", "linux/arm64"] {
        let want = format!("./.heph/ctx/{platform}/cmd/server/server");
        assert!(
            listing.contains(&want),
            "{platform}'s binary must be staged under its own prefix, got: {listing}"
        );
    }

    // The Dockerfile gets what it needs to select one of them without knowing
    // heph's layout.
    let build = fake
        .calls()
        .into_iter()
        .find(|c| c.contains("buildx build"))
        .expect("a buildx build call");
    assert!(
        build.contains("--build-arg CTX_BY_PLATFORM=.heph/ctx"),
        "got: {build}"
    );
    assert!(
        build.contains("--build-arg SRC_BIN=cmd/server/server"),
        "SRC_BIN is relative to the platform prefix, got: {build}"
    );
    Ok(())
}

/// A multi-stage, multi-arch image: the stage and the whole platform list reach
/// the builder, and two targets that differ only by stage are two cache entries.
/// With one entry, one stage's image would be served under the other's name.
#[tokio::test]
async fn test_docker_build_multi_stage_multi_arch() -> anyhow::Result<()> {
    let fake = Fake::new();
    let ws = workspace_with_fake(&fake);
    ws.write_build_file(
        "app",
        r#"
target(
    name = "dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch AS build\nFROM scratch AS runtime\n' > $OUT",
    out = "Dockerfile",
)
target(
    name = "runtime",
    driver = "oci.docker_build",
    context = [":dockerfile"],
    stage = "runtime",
    platforms = ["linux/amd64", "linux/arm64"],
    out = "runtime.tar",
)
target(
    name = "build",
    driver = "oci.docker_build",
    context = [":dockerfile"],
    stage = "build",
    platforms = ["linux/amd64", "linux/arm64"],
    out = "build.tar",
)
"#,
    );

    ws.run("//app:runtime").await?;
    let call = fake
        .calls()
        .into_iter()
        .find(|c| c.contains("buildx build"))
        .expect("a buildx build call");
    assert!(
        call.contains("--platform linux/amd64,linux/arm64"),
        "the whole platform list must reach the builder, got: {call}"
    );
    assert!(
        call.contains("--target runtime"),
        "the stage must reach the builder as --target, got: {call}"
    );

    // Same context, same platforms, different stage: a second build, not a hit.
    ws.run("//app:build").await?;
    assert_eq!(
        fake.builds(),
        2,
        "a different stage is a different image and must not hit the first one's entry"
    );
    let stages: Vec<String> = fake
        .calls()
        .into_iter()
        .filter(|c| c.contains("buildx build"))
        .collect();
    assert!(stages[1].contains("--target build"), "got: {}", stages[1]);
    Ok(())
}

/// A failing build fails the target, and the user sees the builder's own
/// message. The archive never becomes an artifact, so a broken build is never
/// cached.
#[tokio::test]
async fn test_docker_build_build_failure_surfaces_the_builder_error() -> anyhow::Result<()> {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("docker");
    hcore::fsutil::write_executable(
        &bin,
        b"#!/bin/sh\ncase \"$2\" in inspect) echo 'Platforms: linux/amd64'; exit 0;; esac\n\
          echo 'ERROR: failed to solve: unknown instruction: FROOM' >&2\nexit 1\n",
    )
    .expect("write fake");

    let ws = WorkspaceBuilder::new()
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
        .with_plugin("oci", {
            let bin = bin.to_string_lossy().into_owned();
            move |init| {
                Ok(heph::engine::PluginParts::default()
                    .with_provider(Box::new(pluginoci::platform::Provider::new(&init.name)))
                    .with_managed_driver(Box::new(pluginoci::docker_build::Driver::with_binary(
                        bin.clone(),
                    )))
                    .with_managed_driver(Box::new(pluginoci::platform::Driver::with_binary(bin))))
            }
        })
        .build()
        .expect("build workspace");

    ws.write_build_file(
        "bad",
        r#"
target(
    name = "dockerfile",
    driver = "bash",
    run = "echo 'FROOM scratch' > $OUT",
    out = "Dockerfile",
)
target(name = "img", driver = "oci.docker_build", context = [":dockerfile"])
"#,
    );

    let err = ws
        .run("//bad:img")
        .await
        .err()
        .expect("a failing build must fail the target");
    let msg = format!("{err:#}");
    assert!(msg.contains("failed to solve"), "got: {msg}");
    Ok(())
}
