#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! End-to-end coverage for the `oci_*` drivers against the **real** `docker`.
//!
//! The tests in `oci.rs` use a fake binary and run everywhere. They prove that
//! the driver builds the argv it intends and that the engine collects the
//! outputs. They cannot prove that BuildKit accepts the argv, that the archive
//! has the format the driver claims, or that a `COPY` written for heph's context
//! layout resolves. Every assertion here needs a real builder.
//!
//! Every image is `FROM scratch`, so no base image is ever pulled. The tests
//! skip, and do not fail, when there is no usable `docker`. macOS CI has no
//! daemon, for example.
//!
//! The tests of `oci.push`, `oci.pull` and `oci.load` use a temporary
//! `registry:2` container. They need the network once, to pull the registry
//! image, and skip if they cannot get it. They need no host tool except docker:
//! push and pull speak the registry protocol in-process, and load goes through
//! the daemon API.

use crate::common;
use anyhow::Context as _;

use hplugin_oci::pluginoci;
use htestkit::WorkspaceBuilder;
use std::process::Command;
use std::sync::OnceLock;

/// How long a probe may take before the host counts as having no usable docker.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Run a command with a deadline, and kill it if it takes longer.
///
/// Every probe here talks to the daemon, and a broken daemon can hang instead of
/// failing. `docker info` blocks forever when the socket of Docker Desktop does
/// not answer, and that would block the whole test binary. With the deadline,
/// the test skips.
fn probe(args: &[&str]) -> bool {
    probe_bin("docker", args, PROBE_TIMEOUT)
}

/// Whether `tag` is a target's key, which a derived tag is.
fn is_hashin(tag: &str) -> bool {
    tag.strip_prefix(heph::engine::key_record::KEY_FORMAT_NAME)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|hex| hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn probe_for(args: &[&str], timeout: std::time::Duration) -> bool {
    probe_bin("docker", args, timeout)
}

fn probe_bin(bin: &str, args: &[&str], timeout: std::time::Duration) -> bool {
    probe_status(bin, args, timeout) == Some(true)
}

/// The command's stdout when it exited successfully inside the deadline. For
/// probes whose answer is in what they print, not in their exit status.
fn probe_output(bin: &str, args: &[&str], timeout: std::time::Duration) -> Option<String> {
    use std::io::Read as _;
    let mut child = Command::new(bin)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    // Drained while the child runs, so output past the pipe buffer cannot
    // block it into the deadline and turn a working docker into a skip. The
    // reader ends at EOF, which a kill also produces.
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        stdout.read_to_string(&mut out).ok().map(|_| out)
    });
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = reader.join().ok()??;
                return status.success().then_some(out);
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    drop(child.kill());
                    drop(child.wait());
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

/// `Some(success)` when the command ran to completion inside the deadline,
/// `None` when it could not be spawned or had to be killed.
///
/// Some probes accept a failure and refuse only a hang. An example is a question
/// to the daemon about an image that does not exist.
fn probe_status(bin: &str, args: &[&str], timeout: std::time::Duration) -> Option<bool> {
    let Ok(mut child) = Command::new(bin)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return None;
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.success()),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    drop(child.kill());
                    drop(child.wait());
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

/// A usable docker: the CLI, the `buildx` plugin, and a daemon that answers.
///
/// Probed once per process: each check spawns a process, and every test in the
/// file needs the answer.
fn docker_available() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    // `buildx version` proves the plugin is installed; `buildx inspect
    // --bootstrap` proves that a builder is reachable. It is the exact call that
    // `//@heph/oci:platform` makes, so if it works the driver works.
    //
    // Do not use `docker info`: it asks every configured builder, so one stale
    // context makes it hang even when builds work. A Docker Desktop entry that
    // stays after a switch to another runtime is such a context.
    //
    // The exit status of `buildx inspect --bootstrap` is not enough. When the
    // daemon is down (OrbStack is stopped, for example), it still exits 0 and
    // prints `Error: failed to connect to the docker API` in place of the
    // platforms. So the probe requires the `Platforms:` line, which that target
    // reads. Otherwise every docker test would run without a daemon, and fail.
    *OK.get_or_init(|| {
        probe(&["buildx", "version"])
            && probe_output(
                "docker",
                &["buildx", "inspect", "--bootstrap"],
                PROBE_TIMEOUT,
            )
            .is_some_and(|out| has_platforms(&out))
    })
}

/// Whether `buildx inspect` output names a platform: a `Platforms:` line whose
/// first entry is non-empty, the same rule `docker_build`'s parser applies.
fn has_platforms(inspect: &str) -> bool {
    inspect.lines().any(|l| {
        l.trim_start()
            .strip_prefix("Platforms:")
            .and_then(|p| p.split(',').next())
            .is_some_and(|first| !first.trim().is_empty())
    })
}

#[test]
fn the_docker_probe_needs_a_platform() {
    let down = "Name:          orbstack\nDriver:        \nError:         failed to connect to the docker API at unix:///x.sock\n\nNodes:\n";
    assert!(!has_platforms(down), "a daemon that is down is a skip");
    let up = "Name: default\nDriver: docker\nNodes:\nName: default\nStatus: running\nPlatforms: linux/arm64, linux/amd64\n";
    assert!(has_platforms(up));
    assert!(!has_platforms("Platforms:\n"));
    assert!(
        !has_platforms("Platforms: , linux/amd64\n"),
        "the parser reads the first entry"
    );
    let two_nodes = "Nodes:\nName: a\nPlatforms:\nName: b\nPlatforms: linux/amd64*\n";
    assert!(has_platforms(two_nodes));
}

#[test]
fn probe_output_reports_success_failure_and_timeout() {
    let ok = probe_output("sh", &["-c", "echo hi"], PROBE_TIMEOUT);
    assert_eq!(ok.as_deref(), Some("hi\n"));
    assert_eq!(
        probe_output("sh", &["-c", "echo hi; exit 1"], PROBE_TIMEOUT),
        None
    );
    let slow = probe_output(
        "sh",
        &["-c", "sleep 5"],
        std::time::Duration::from_millis(200),
    );
    assert_eq!(slow, None, "a probe past its deadline is a skip");
    // More than any pipe buffer, so the child would block without the reader.
    let big = probe_output(
        "sh",
        &["-c", "head -c 300000 /dev/zero | tr '\\0' x"],
        PROBE_TIMEOUT,
    );
    assert_eq!(big.map(|s| s.len()), Some(300_000));
}

/// Whether the *default* buildx builder can write an image archive to a file.
///
/// It very often cannot. The plain `docker` driver, the default of a stock
/// Docker Engine, has no file exporters. It can only load into the daemon or
/// push, so `--output type=oci,dest=…` and `type=docker,dest=…` both fail.
/// `docker_build` needs a `docker-container` builder, or a daemon that uses the
/// containerd image store.
///
/// There is no cheap way to ask (`buildx inspect` reports the driver but not the
/// image store), so the probe is a real one-platform build.
fn default_builder_can_export() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        if !docker_available() {
            return false;
        }
        let Ok(dir) = tempfile::tempdir() else {
            return false;
        };
        let ctx = dir.path();
        if std::fs::write(ctx.join("Dockerfile"), "FROM scratch\n").is_err() {
            return false;
        }
        probe_for(
            &[
                "buildx",
                "build",
                "--output",
                &format!("type=oci,dest={}", ctx.join("probe.tar").display()),
                &ctx.display().to_string(),
            ],
            std::time::Duration::from_secs(120),
        )
    })
}

/// Skip, and do not fail, when the host has no docker: `oci.rs` covers the
/// drivers everywhere.
macro_rules! require_docker {
    () => {
        if !docker_available() {
            eprintln!("skipping: no usable docker (needs buildx and a running daemon)");
            return Ok(());
        }
    };
}

/// A builder every archive-producing test can use.
///
/// `None` means that the default builder works, as with a containerd-backed
/// daemon or OrbStack. Otherwise the test gets a temporary `docker-container`
/// builder, removed when it drops. A user of a stock Docker Engine has to create
/// one too: `docker_build` writes an archive, and the plain `docker` driver
/// cannot write one.
///
/// `Err` when neither is possible: the caller skips.
fn test_builder() -> Result<Option<ContainerBuilder>, ()> {
    if default_builder_can_export() {
        return Ok(None);
    }
    ContainerBuilder::create().map(Some).ok_or(())
}

/// The `builder = "…"` line to put in a BUILD file, if one is needed.
fn builder_attr(b: &Option<ContainerBuilder>) -> String {
    b.as_ref()
        .map_or_else(String::new, |b| format!("builder = \"{}\",", b.name))
}

/// Resolve a builder for the test, or skip.
macro_rules! require_builder {
    () => {
        match test_builder() {
            Ok(b) => b,
            Err(()) => {
                eprintln!(
                    "skipping: the default buildx builder cannot export an image archive and a \
                     docker-container builder could not be created"
                );
                return Ok(());
            }
        }
    };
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
        .with_plugin("oci", |init| {
            Ok(heph::engine::PluginParts::default()
                .with_provider(Box::new(pluginoci::platform::Provider::new(&init.name)))
                .with_managed_driver(Box::new(pluginoci::docker_build::Driver::new()))
                .with_managed_driver(Box::new(pluginoci::platform::Driver::new()))
                .with_managed_driver(Box::new(pluginoci::load::Driver::new()))
                .with_managed_driver(Box::new(pluginoci::push::Driver::new()))
                .with_managed_driver(Box::new(pluginoci::pull::Driver::new())))
        })
        .build()
        .expect("build workspace")
}

/// A temporary `registry:2` on a random host port, removed on drop.
///
/// `oci.push` and `oci.pull` only speak `docker://`, so testing them needs a
/// registry. With a local one, the test uses the network only once, to pull the
/// registry image.
struct Registry {
    id: String,
    port: u16,
}

impl Registry {
    /// `None` when the registry image cannot be pulled or the container never
    /// starts listening. The caller then skips and does not fail.
    fn start() -> Option<Self> {
        if !probe_for(&["pull", "registry:2"], std::time::Duration::from_secs(120)) {
            return None;
        }
        // Port 0 lets the daemon pick, so parallel tests (and anything else on
        // the machine) cannot collide on a fixed port.
        let out = Command::new("docker")
            .args(["run", "-d", "-p", "127.0.0.1:0:5000", "registry:2"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let port = Self::host_port(&id)?;
        let reg = Registry { id, port };
        reg.wait_ready().then_some(reg)
    }

    fn host_port(id: &str) -> Option<u16> {
        let out = Command::new("docker")
            .args(["port", id, "5000/tcp"])
            .output()
            .ok()?;
        // `127.0.0.1:49154` (possibly several lines, one per family).
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|l| l.rsplit_once(':').and_then(|(_, p)| p.trim().parse().ok()))
    }

    /// The container is "created" long before the registry binds its port, so try
    /// to connect until it answers.
    fn wait_ready(&self) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while std::time::Instant::now() < deadline {
            if std::net::TcpStream::connect(("127.0.0.1", self.port)).is_ok() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        false
    }

    /// The status line of a `HEAD` for `repo:reference`'s manifest.
    ///
    /// Raw HTTP over a socket: one request to a plain-HTTP registry on loopback
    /// does not justify an HTTP client dependency.
    fn manifest_status(&self, repo: &str, reference: &str) -> anyhow::Result<String> {
        use std::io::{BufRead as _, Write as _};
        let host = self.host();
        let timeout = std::time::Duration::from_secs(30);
        let addr: std::net::SocketAddr = host
            .parse()
            .with_context(|| format!("registry address {host}"))?;
        let mut conn = std::net::TcpStream::connect_timeout(&addr, timeout)
            .with_context(|| format!("connect to the registry at {host}"))?;
        conn.set_read_timeout(Some(timeout))
            .context("set the read timeout")?;
        write!(
            conn,
            "HEAD /v2/{repo}/manifests/{reference} HTTP/1.1\r\nHost: {host}\r\n\
             Accept: application/vnd.oci.image.index.v1+json, \
             application/vnd.oci.image.manifest.v1+json, \
             application/vnd.docker.distribution.manifest.list.v2+json, \
             application/vnd.docker.distribution.manifest.v2+json\r\n\
             Connection: close\r\n\r\n"
        )
        .context("send the manifest request")?;
        let mut line = String::new();
        std::io::BufReader::new(conn)
            .read_line(&mut line)
            .context("read the registry's status line")?;
        Ok(line.trim_end().to_string())
    }

    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        drop(Command::new("docker").args(["rm", "-f", &self.id]).output());
    }
}

/// The entry names inside the built archive. An OCI layout archive and a docker
/// one differ in this listing, so a test uses it to check `format`.
///
/// Takes the archive bytes and not a path: the artifact is content in the cache,
/// and only the engine knows where it is on disk.
fn archive_entries(tar_bytes: &[u8]) -> Vec<String> {
    tar::Archive::new(std::io::Cursor::new(tar_bytes))
        .entries()
        .expect("read archive")
        .map(|e| {
            e.expect("archive entry")
                .path()
                .expect("entry path")
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// Read one file out of the built archive.
fn archive_file(tar_bytes: &[u8], name: &str) -> String {
    use std::io::Read as _;
    for entry in tar::Archive::new(std::io::Cursor::new(tar_bytes))
        .entries()
        .expect("read archive")
    {
        let mut entry = entry.expect("archive entry");
        if entry.path().expect("entry path").to_string_lossy() == name {
            let mut s = String::new();
            entry.read_to_string(&mut s).expect("read entry");
            return s;
        }
    }
    panic!("{name} not found in the archive");
}

/// Read one file out of a directory-shaped artifact (an OCI layout).
fn artifact_file(result: &heph::engine::EResult, name: &str) -> String {
    use heph::hartifactcontent::WalkEntryKind;
    use std::io::Read as _;
    for artifact in &result.artifacts {
        for entry in artifact.walk().expect("walk artifacts") {
            let entry = entry.expect("artifact entry");
            if !entry.path.ends_with(name) {
                continue;
            }
            if let WalkEntryKind::File { mut data, .. } = entry.kind {
                let mut s = String::new();
                data.read_to_string(&mut s).expect("read artifact entry");
                return s;
            }
        }
    }
    panic!("{name} not found in the artifact");
}

/// The first `sha256:<hex>` digest in an OCI JSON document.
///
/// It searches the text and uses no JSON parser: these tests need only that one
/// digest from the index.
fn digest_of(json: &str) -> String {
    json.split_once("\"digest\":\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(digest, _)| digest.to_string())
        .unwrap_or_else(|| panic!("no digest in: {json}"))
}

/// The in-archive path of a blob named by an `algo:hex` digest.
fn blob_path(digest: &str) -> String {
    let (algo, hex) = digest.split_once(':').expect("algo:hex digest");
    format!("blobs/{algo}/{hex}")
}

/// The image archive a `docker_build` target produced, as bytes.
///
/// It asks for the default output group only. A run without a group would also
/// return the `digest` group, and the two together are not a tar.
async fn archive_of(ws: &htestkit::Workspace, addr: &str) -> anyhow::Result<Vec<u8>> {
    let result = ws.run_addr_outputs(addr, &[""]).await?;
    Ok(common::artifact_bytes(&result))
}

/// A real BuildKit build through the driver: buildx accepts the argv, the
/// archive is a real OCI layout, and the digest output is the image's own
/// digest.
#[tokio::test]
async fn test_real_docker_builds_an_oci_archive_and_a_real_digest() -> anyhow::Result<()> {
    require_docker!();
    let builder = require_builder!();
    let ws = workspace();
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "payload", driver = "bash", run = "echo payload > $OUT", out = "payload.txt")
target(
    name = "dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch\nCOPY app/payload.txt /payload.txt\n' > $OUT",
    out = "Dockerfile",
)
target(
    name = "img",
    driver = "oci.docker_build",
    context = [":dockerfile", ":payload"],
    {builder}
)
"#,
            builder = builder_attr(&builder)
        ),
    );

    let entries = archive_entries(&archive_of(&ws, "//app:img").await?);
    assert!(
        entries.iter().any(|e| e == "oci-layout"),
        "an oci-format archive must carry an oci-layout marker, got: {entries:?}"
    );
    assert!(
        entries.iter().any(|e| e == "index.json"),
        "an oci-format archive must carry an index.json, got: {entries:?}"
    );

    // The digest group must be the image's real digest, not a placeholder.
    let digest = ws.run_addr_outputs("//app:img", &["digest"]).await?;
    let digest = common::artifact_string(&digest).trim().to_string();
    let hex = digest
        .strip_prefix("sha256:")
        .unwrap_or_else(|| panic!("digest must be sha256-prefixed, got: {digest}"));
    assert!(
        hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()),
        "digest must be a full sha256, got: {digest}"
    );
    Ok(())
}

/// `format = "docker"` must produce an archive that `docker load` can read. The
/// producer and the consumer each state the format, and a mismatch shows only
/// after a whole build.
///
/// The Dockerfile `COPY`s a cross-package dep through `SRC_BIN`, so this also
/// pins that `format` selects the exporter and nothing else: the build context
/// is the workspace root under both formats. With a context rooted at the
/// package, the build would fail here.
#[tokio::test]
async fn test_real_docker_format_produces_a_docker_archive() -> anyhow::Result<()> {
    require_docker!();
    let builder = require_builder!();
    let ws = workspace();
    ws.write_build_file(
        "cmd/server",
        r#"
target(name = "bin", driver = "bash", run = "echo server-binary > $OUT", out = "server")
"#,
    );
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(
    name = "dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch\nARG SRC_BIN\nCOPY ${{SRC_BIN}} /usr/bin/server\n' > $OUT",
    out = "Dockerfile",
)
target(
    name = "img",
    driver = "oci.docker_build",
    format = "docker",
    context = {{"": [":dockerfile"], "bin": ["//cmd/server:bin"]}},
    {builder}
)
"#,
            builder = builder_attr(&builder)
        ),
    );

    let entries = archive_entries(&archive_of(&ws, "//app:img").await?);
    // `docker load` reads `manifest.json`, and an OCI-format archive does not
    // have it. Recent BuildKit versions also write an `index.json` and an
    // `oci-layout` in a docker-format tar, so those two prove nothing.
    assert!(
        entries.iter().any(|e| e == "manifest.json"),
        "a docker-format archive is identified by manifest.json, got: {entries:?}"
    );
    Ok(())
}

/// The three rules of `context` in one build: deps are staged at their
/// workspace-relative paths, the workspace root is the build context, and each
/// group is exported as `SRC_<GROUP>`. A `COPY` through the build arg resolves
/// only if all three hold. A wrong context root or a wrong arg value fails the
/// build.
#[tokio::test]
async fn test_real_docker_copies_a_cross_package_dep_through_the_src_arg() -> anyhow::Result<()> {
    require_docker!();
    let builder = require_builder!();
    let ws = workspace();
    ws.write_build_file(
        "cmd/server",
        r#"
target(name = "bin", driver = "bash", run = "echo server-binary > $OUT", out = "server")
"#,
    );
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(
    name = "dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch\nARG SRC_BIN\nCOPY ${{SRC_BIN}} /usr/bin/server\n' > $OUT",
    out = "Dockerfile",
)
target(
    name = "img",
    driver = "oci.docker_build",
    context = {{"": [":dockerfile"], "bin": ["//cmd/server:bin"]}},
    {builder}
)
"#,
            builder = builder_attr(&builder)
        ),
    );

    // The test is that this succeeds: BuildKit resolves `COPY ${SRC_BIN}` in the
    // context that heph gave it, and fails if the path is not there.
    let entries = archive_entries(&archive_of(&ws, "//app:img").await?);
    assert!(
        !entries.is_empty(),
        "the build must have produced a real archive"
    );
    Ok(())
}

/// `stage` must limit the build to one stage and what it needs. The other stage
/// here cannot build, so the test fails if the driver drops `--target`, or
/// passes it where buildx ignores it.
#[tokio::test]
async fn test_real_docker_builds_only_the_selected_stage() -> anyhow::Result<()> {
    require_docker!();
    let builder = require_builder!();
    let ws = workspace();
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(
    name = "dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch AS good\nCOPY app/payload.txt /ok\n\nFROM scratch AS bad\nCOPY app/does-not-exist /bad\n' > $OUT",
    out = "Dockerfile",
)
target(name = "payload", driver = "bash", run = "echo payload > $OUT", out = "payload.txt")
target(
    name = "good",
    driver = "oci.docker_build",
    stage = "good",
    out = "good.tar",
    context = [":dockerfile", ":payload"],
    {builder}
)
target(
    name = "bad",
    driver = "oci.docker_build",
    stage = "bad",
    out = "bad.tar",
    context = [":dockerfile", ":payload"],
    {builder}
)
"#,
            builder = builder_attr(&builder)
        ),
    );

    ws.run("//app:good").await?;

    let err = ws
        .run("//app:bad")
        .await
        .err()
        .expect("the stage that COPYs a missing file must fail");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("does-not-exist") || msg.contains("failed to compute cache key"),
        "the builder's own error must survive, got: {msg}"
    );
    Ok(())
}

/// A multi-platform build produces an index with an entry per platform. Only a
/// real build can show this, because BuildKit writes the manifest list, not the
/// driver.
#[tokio::test]
async fn test_real_docker_multi_arch_build_indexes_both_platforms() -> anyhow::Result<()> {
    require_docker!();
    let builder = require_builder!();
    let ws = workspace();
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "payload", driver = "bash", run = "echo payload > $OUT", out = "payload.txt")
target(
    name = "dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch\nCOPY app/payload.txt /payload.txt\n' > $OUT",
    out = "Dockerfile",
)
target(
    name = "img",
    driver = "oci.docker_build",
    context = [":dockerfile", ":payload"],
    platforms = ["linux/amd64", "linux/arm64"],
    {builder}
)
"#,
            builder = builder_attr(&builder)
        ),
    );

    let tar = archive_of(&ws, "//app:img").await?;
    // The archive's top-level index.json points at *another* index, the manifest
    // list. The per-platform entries are in that blob, so follow the digest.
    let root = archive_file(&tar, "index.json");
    let manifest_list = archive_file(&tar, &blob_path(&digest_of(&root)));
    let manifest_list: String = manifest_list
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    for arch in ["amd64", "arm64"] {
        assert!(
            manifest_list.contains(&format!("\"architecture\":\"{arch}\"")),
            "the manifest list must carry a {arch} entry, got: {manifest_list}"
        );
    }
    Ok(())
}

/// The daemon must hold the image under each of the three kinds of ref:
///
/// - the full ref that a BUILD file names;
/// - the ref derived from the input hash when the BUILD file names nothing;
/// - a repository from the BUILD file with a derived tag.
///
/// Only a daemon can confirm this. The archive has `RepoTags`, but a
/// containerd-backed daemon ignores them and reads the OCI layout, so the driver
/// sets the tag itself after the load. A fake cannot tell whether that worked.
#[tokio::test]
async fn test_real_docker_load_tags_the_image_in_the_daemon() -> anyhow::Result<()> {
    require_docker!();
    let builder = require_builder!();
    // The package is unique per process so the *derived* repository is too:
    // parallel runs, and leftovers from a killed one, share the daemon.
    let pkg = format!("app{}", std::process::id());
    // One `_`-joined component, matching `docker_repo`: a `/` path would let
    // docker read the first segment as a registry host.
    let repo = format!("{pkg}_img");
    let tag = format!("heph-e2e-oci-load:{}", std::process::id());
    // A ref naming a repository and no tag: the tag stays derived.
    let named_repo = format!("heph-e2e-oci-named{}", std::process::id());

    let ws = workspace();
    ws.write_build_file(
        &pkg,
        &format!(
            r#"
target(name = "payload", driver = "bash", run = "echo payload > $OUT", out = "payload.txt")
target(
    name = "dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch\nCOPY {pkg}/payload.txt /payload.txt\n' > $OUT",
    out = "Dockerfile",
)
target(
    name = "img",
    driver = "oci.docker_build",
    format = "docker",
    context = [":dockerfile", ":payload"],
    {builder}
)
target(name = "load", driver = "oci.load", image = ":img", tag = "{tag}")
target(name = "autoload", driver = "oci.load", image = ":img")
target(name = "namedload", driver = "oci.load", image = ":img", tag = "{named_repo}")
"#,
            builder = builder_attr(&builder),
        ),
    );

    let loaded = ws.run(&format!("//{pkg}:load")).await;
    let autoloaded = ws.run(&format!("//{pkg}:autoload")).await;
    let namedloaded = ws.run(&format!("//{pkg}:namedload")).await;
    // Read the daemon's state, then clean up, then assert: the daemon is shared
    // and a failed assertion must not leave images behind.
    let explicit = Command::new("docker")
        .args(["image", "inspect", &tag])
        .output();
    // Looked up by the package prefix, not by the exact repository. If the name
    // is derived in another way, the assertion below fails and shows that name.
    // An exact lookup would return an empty list and show nothing.
    let derived = Command::new("docker")
        .args([
            "images",
            "--format",
            "{{.Repository}}:{{.Tag}}",
            "--filter",
            &format!("reference={pkg}*"),
        ])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    // The repository-only ref is looked up by its repository, so for a wrong
    // *tag* the assertion fails and shows the name that was used.
    let named = Command::new("docker")
        .args([
            "images",
            "--format",
            "{{.Repository}}:{{.Tag}}",
            "--filter",
            &format!("reference={named_repo}"),
        ])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    drop(Command::new("docker").args(["rmi", "-f", &tag]).output());
    for line in derived.lines().chain(named.lines()) {
        drop(Command::new("docker").args(["rmi", "-f", line]).output());
    }

    let loaded = loaded?;
    let autoloaded = autoloaded?;
    let namedloaded = namedloaded?;
    assert!(
        explicit.is_ok_and(|o| o.status.success()),
        "the tag {tag} must exist in the daemon after oci.load"
    );
    // The output is the ref, and this exact string must resolve in the daemon.
    // So the derived refs below are compared with what the daemon lists, not
    // with a string that the driver built.
    let loaded_ref = String::from_utf8(common::artifact_bytes(&loaded))?;
    assert_eq!(
        loaded_ref, tag,
        "an explicit `tag` is the ref the target outputs"
    );
    // The derived tag is the one a caller can predict from the graph, and the
    // only one the untagged target produced.
    let derived: Vec<&str> = derived.lines().collect();
    assert_eq!(
        derived.len(),
        1,
        "exactly one derived tag under {pkg}*, got: {derived:?}"
    );
    let (got_repo, hash) = derived[0].rsplit_once(':').unwrap_or((derived[0], ""));
    assert_eq!(
        got_repo, repo,
        "the repository is one `_`-joined component; a `/` path would let docker \
         read the first segment as a registry host"
    );
    assert!(
        is_hashin(hash),
        "the derived tag must be the input hash, got: {:?}",
        derived[0]
    );
    // The derived ref holds an input hash, so nobody can write it by hand: a
    // caller reads it from the output. The output must be exactly the ref that
    // the daemon holds.
    let autoloaded_ref = String::from_utf8(common::artifact_bytes(&autoloaded))?;
    assert_eq!(
        autoloaded_ref, derived[0],
        "the ref the target outputs must be the one the daemon reports"
    );

    // A ref that names only a repository keeps the user's name and derives the
    // tag. The daemon must hold it under that repository, or the user's
    // `docker run` does not find it.
    let named: Vec<&str> = named.lines().collect();
    assert_eq!(
        named.len(),
        1,
        "exactly one image under {named_repo}, got: {named:?}"
    );
    let named_ref = String::from_utf8(common::artifact_bytes(&namedloaded))?;
    assert_eq!(
        named_ref, named[0],
        "the repository is the one the BUILD file gave, the tag the derived one"
    );
    let (got_repo, got_tag) = named_ref.rsplit_once(':').unwrap_or((&named_ref, ""));
    assert_eq!(got_repo, named_repo, "the repository is carried as written");
    // Its own input hash, not the untagged target's: the repository is part of
    // the def, so these are two different targets.
    assert!(
        is_hashin(got_tag),
        "the tag must still be derived, got: {named_ref:?}"
    );
    Ok(())
}

/// The default `format = "oci"` end to end: buildx writes an OCI archive, and
/// the driver converts it to the docker format when it loads it into the daemon.
///
/// The conversion is needed because `docker load` accepts an OCI archive only on
/// a daemon with the containerd image store, which is not the default
/// everywhere. Only a real daemon shows whether it accepts the converted
/// archive.
#[tokio::test]
async fn test_real_oci_archive_loads_into_the_daemon() -> anyhow::Result<()> {
    require_docker!();
    let builder = require_builder!();
    let tag = format!("heph-e2e-oci-archive-load:{}", std::process::id());

    let ws = workspace();
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "payload", driver = "bash", run = "echo payload > $OUT", out = "payload.txt")
target(
    name = "dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch\nCOPY app/payload.txt /payload.txt\n' > $OUT",
    out = "Dockerfile",
)
target(
    name = "img",
    driver = "oci.docker_build",
    context = [":dockerfile", ":payload"],
    {builder}
)
target(name = "load", driver = "oci.load", image = ":img", tag = "{tag}")
"#,
            builder = builder_attr(&builder),
        ),
    );

    let loaded = ws.run("//app:load").await;
    let inspect = Command::new("docker")
        .args(["image", "inspect", &tag])
        .output();
    drop(Command::new("docker").args(["rmi", "-f", &tag]).output());

    loaded?;
    assert!(
        inspect.is_ok_and(|o| o.status.success()),
        "the tag {tag} must exist in the daemon after loading an OCI archive"
    );
    Ok(())
}

/// The daemon's own clock, for a `docker events` window. The host's clock can
/// differ: Docker Desktop and OrbStack run the daemon in a VM.
fn daemon_now() -> anyhow::Result<String> {
    let out = Command::new("docker")
        .args(["info", "--format", "{{.SystemTime}}"])
        .output()
        .context("ask the daemon for its time")?;
    anyhow::ensure!(out.status.success(), "docker info failed: {out:?}");
    Ok(String::from_utf8(out.stdout)
        .context("decode the daemon's time")?
        .trim()
        .to_string())
}

/// How many times the daemon tagged `name` between `since` and `until`.
///
/// Every load ends by tagging its ref, so this counts the loads of a ref that no
/// other test uses. A run that finds the image already there tags nothing.
fn tag_events(name: &str, since: &str, until: &str) -> anyhow::Result<usize> {
    let out = Command::new("docker")
        .args([
            "events",
            "--since",
            since,
            "--until",
            until,
            "--filter",
            "type=image",
            "--filter",
            "event=tag",
            "--format",
            "{{.Actor.Attributes.name}}",
        ])
        .output()
        .context("read the daemon's events")?;
    anyhow::ensure!(out.status.success(), "docker events failed: {out:?}");
    Ok(String::from_utf8(out.stdout)
        .context("decode the daemon's events")?
        .lines()
        .filter(|l| l.trim() == name)
        .count())
}

fn image_id(name: &str) -> Option<String> {
    let out = Command::new("docker")
        .args(["image", "inspect", "--format", "{{.Id}}", name])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A rerun of a load whose tag already names the image loads nothing. When the
/// tag is stale (moved to another image, or removed), the rerun loads again.
///
/// Without the skip, a rerun converts and uploads a large image, which takes
/// tens of seconds and changes nothing. The check must be by content, because
/// anyone can move an explicit tag. The test reads the daemon's events, because
/// only the daemon knows whether it was asked to load.
#[tokio::test]
async fn test_real_docker_load_reloads_only_a_stale_tag() -> anyhow::Result<()> {
    require_docker!();
    let builder = require_builder!();
    let tag = format!("heph-e2e-oci-reload:{}", std::process::id());

    let ws = workspace();
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "payload", driver = "bash", run = "echo payload > $OUT", out = "payload.txt")
target(name = "other_payload", driver = "bash", run = "echo other > $OUT", out = "other.txt")
target(
    name = "dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch\nCOPY app/payload.txt /payload.txt\n' > $OUT",
    out = "Dockerfile",
)
target(
    name = "other_dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch\nCOPY app/other.txt /other.txt\n' > $OUT",
    out = "Other.dockerfile",
)
target(name = "img", driver = "oci.docker_build", context = [":dockerfile", ":payload"], {builder})
target(
    name = "other_img",
    driver = "oci.docker_build",
    dockerfile = ":other_dockerfile",
    context = [":other_payload"],
    {builder}
)
target(name = "load", driver = "oci.load", image = ":img", tag = "{tag}")
target(name = "load_other", driver = "oci.load", image = ":other_img", tag = "{tag}")
"#,
            builder = builder_attr(&builder),
        ),
    );

    // The daemon is shared, so remove what the test leaves in it, however the
    // test ends.
    let mut cleanup = DaemonCleanup {
        tag: tag.clone(),
        images: Vec::new(),
    };

    let first = ws.run("//app:load").await?;
    let loaded_id = image_id(&tag).context("the first load must leave the tag in the daemon")?;

    let t0 = daemon_now()?;
    let again = ws.run("//app:load").await?;
    assert_eq!(
        tag_events(&tag, &t0, &daemon_now()?)?,
        0,
        "a rerun with the tag already on this image must not load it again"
    );
    assert_eq!(
        common::artifact_bytes(&again),
        common::artifact_bytes(&first),
        "a skipped load writes the same ref a load does"
    );

    ws.run("//app:load_other").await?;
    let moved_id = image_id(&tag).context("the other load must leave the tag in the daemon")?;
    cleanup.images.push(moved_id.clone());
    assert_ne!(
        moved_id, loaded_id,
        "the other image must have taken the tag, or the next step tests nothing"
    );
    let t1 = daemon_now()?;
    ws.run("//app:load").await?;
    assert_eq!(
        tag_events(&tag, &t1, &daemon_now()?)?,
        1,
        "a tag moved onto another image is loaded over"
    );
    assert_eq!(image_id(&tag).as_deref(), Some(loaded_id.as_str()));

    let removed = Command::new("docker")
        .args(["rmi", "-f", &tag])
        .output()
        .context("remove the tag")?;
    assert!(removed.status.success(), "docker rmi failed: {removed:?}");
    assert_eq!(
        image_id(&tag),
        None,
        "the tag must be gone, or the next step tests nothing"
    );
    ws.run("//app:load").await?;
    assert_eq!(
        image_id(&tag).as_deref(),
        Some(loaded_id.as_str()),
        "a removed tag is loaded again"
    );
    Ok(())
}

/// Removes a test's tag, and the untagged images it names, from the shared
/// daemon when the test ends, whether it passed, failed or panicked.
struct DaemonCleanup {
    tag: String,
    /// Removed without `-f`, so an image that still has another name stays.
    images: Vec<String>,
}

impl Drop for DaemonCleanup {
    fn drop(&mut self) {
        drop(
            Command::new("docker")
                .args(["rmi", "-f", &self.tag])
                .output(),
        );
        for id in &self.images {
            drop(Command::new("docker").args(["rmi", id]).output());
        }
    }
}

/// A multi-arch image end to end, against a real registry. A two-platform image
/// is pushed with its whole manifest list. It is pulled back as an OCI layout
/// that still holds both platforms, and is the `bases` entry of another
/// two-platform build.
///
/// Each step can go wrong with no error of its own. A push can send one platform
/// only. A pull without `all_platforms` gives a layout with no manifest for half
/// the build. `FROM base` resolves only if the `oci-layout://` build context is
/// passed correctly. Only a registry and a real builder can show this.
#[tokio::test]
async fn test_real_multi_arch_push_pull_and_build_from_the_pulled_base() -> anyhow::Result<()> {
    require_docker!();
    let builder = require_builder!();
    let Some(registry) = Registry::start() else {
        eprintln!("skipping: could not start a local registry:2 (no network, or no daemon)");
        return Ok(());
    };

    let ws = workspace();
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "payload", driver = "bash", run = "echo payload > $OUT", out = "payload.txt")
target(
    name = "dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch\nCOPY app/payload.txt /payload.txt\n' > $OUT",
    out = "Dockerfile",
)
target(
    name = "img",
    driver = "oci.docker_build",
    context = [":dockerfile", ":payload"],
    platforms = ["linux/amd64", "linux/arm64"],
    {builder}
)
target(
    name = "push",
    driver = "oci.push",
    image = ":img",
    ref = "{host}/heph-e2e/app:multi",
    insecure = True,
)
target(
    name = "base",
    driver = "oci.pull",
    ref = "{host}/heph-e2e/app:multi",
    layout = True,
    all_platforms = True,
    insecure = True,
)
target(
    name = "derived_dockerfile",
    driver = "bash",
    run = "printf 'FROM base\nCOPY app/payload.txt /again.txt\n' > $OUT",
    out = "Dockerfile.derived",
)
target(
    name = "derived",
    driver = "oci.docker_build",
    dockerfile = "Dockerfile.derived",
    out = "derived.tar",
    context = [":derived_dockerfile", ":payload"],
    bases = {{"base": [":base"]}},
    platforms = ["linux/amd64", "linux/arm64"],
    {builder}
)
"#,
            host = registry.host(),
            builder = builder_attr(&builder),
        ),
    );

    ws.run("//app:push").await?;

    // The pulled layout must still cover both platforms, because the derived
    // build below needs them. This holds only when the push sends the whole
    // manifest list and the pull sets `all_platforms`.
    //
    // buildx resolves `oci-layout://` through the tagged entry in `index.json`.
    // The per-platform entries are in the index that it points at.
    let pulled = ws.run("//app:base").await?;
    let layout_files = common::artifact_paths(&pulled);
    assert!(
        layout_files.iter().any(|p| p.ends_with("index.json")),
        "an OCI layout must have an index.json, got: {layout_files:?}"
    );
    let index = artifact_file(&pulled, "index.json");
    assert!(
        index.contains("org.opencontainers.image.ref.name"),
        "the layout needs a tag for buildx to resolve `FROM base`, got: {index}"
    );
    let manifest_list: String = artifact_file(&pulled, &blob_path(&digest_of(&index)))
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    for arch in ["amd64", "arm64"] {
        assert!(
            manifest_list.contains(&format!("\"architecture\":\"{arch}\"")),
            "the pulled layout must keep the {arch} instance, got: {manifest_list}"
        );
    }

    // `FROM base` against the pulled layout, for both platforms: fails if the
    // build context is not passed or the base has one platform only.
    let derived = archive_entries(&archive_of(&ws, "//app:derived").await?);
    assert!(
        derived.iter().any(|e| e == "index.json"),
        "the derived image must be a real OCI archive, got: {derived:?}"
    );
    Ok(())
}

/// heph substitutes the references in `ref`. The repository comes from another
/// target's output through `${read://…}`, and the tag is `${image_hashout}`, the
/// hashout of the image's archive. Pulling that exact tag back proves that both
/// were substituted. A reference left as text fails to parse before anything is
/// pushed, and a wrong tag pulls nothing.
#[tokio::test]
async fn test_real_push_resolves_a_deferred_ref_and_the_image_hashout() -> anyhow::Result<()> {
    require_docker!();
    let builder = require_builder!();
    let Some(registry) = Registry::start() else {
        eprintln!("skipping: could not start a local registry:2 (no network, or no daemon)");
        return Ok(());
    };

    let ws = workspace();
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "payload", driver = "bash", run = "echo payload > $OUT", out = "payload.txt")
target(
    name = "dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch\nCOPY app/payload.txt /payload.txt\n' > $OUT",
    out = "Dockerfile",
)
target(
    name = "img",
    driver = "oci.docker_build",
    context = [":dockerfile", ":payload"],
    {builder}
)
target(name = "repo", driver = "bash", run = "echo {host}/heph-e2e/tagged > $OUT", out = "repo.txt")
target(
    name = "push",
    driver = "oci.push",
    image = ":img",
    ref = "${{read://app:repo}}:${{image_hashout}}",
    insecure = True,
)
"#,
            host = registry.host(),
            builder = builder_attr(&builder),
        ),
    );

    let pushed = ws.run_addr_outputs("//app:push", &[""]).await?;

    let img = ws.run_addr_outputs("//app:img", &[""]).await?;
    let [archive] = img.artifacts.as_slice() else {
        panic!("the image has one archive artifact");
    };
    let hashout = archive.hashout()?;
    assert!(!hashout.is_empty(), "the archive must carry a hashout");

    let status = registry.manifest_status("heph-e2e/tagged", &hashout)?;
    assert!(
        status.starts_with("HTTP/1.1 200"),
        "the push must have tagged the image {hashout}, the registry answered: {status}"
    );
    // The output is the resolved reference of the push and nothing else, so
    // `${read://app:push}` gives a later target exactly that.
    assert_eq!(
        artifact_file(&pushed, "push.ref"),
        format!("{}/heph-e2e/tagged:{hashout}", registry.host()),
    );
    Ok(())
}

/// A `docker-container` buildx builder, removed on drop.
///
/// Creating one needs the network the first time (BuildKit's own image), so a
/// failure here is a skip.
struct ContainerBuilder {
    name: String,
}

impl ContainerBuilder {
    fn create() -> Option<Self> {
        // Unique per instance, not only per process. Tests run in parallel and
        // each one removes its builder on drop, so with a shared name one test
        // would remove the builder while another builds with it.
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let name = format!(
            "heph-e2e-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        probe_for(
            &[
                "buildx",
                "create",
                "--name",
                &name,
                "--driver",
                "docker-container",
                "--bootstrap",
            ],
            std::time::Duration::from_secs(180),
        )
        .then_some(ContainerBuilder { name })
    }
}

impl Drop for ContainerBuilder {
    fn drop(&mut self) {
        drop(
            Command::new("docker")
                .args(["buildx", "rm", "-f", &self.name])
                .output(),
        );
    }
}

/// `builder` makes a multi-platform build possible on a host whose current
/// builder is the plain daemon one, which is the default of `docker buildx`.
///
/// It must also reach the *probe*. With `platforms` unset, the cache key holds
/// the builder's default platform. A probe of the wrong builder would key the
/// target on a platform that it never built.
#[tokio::test]
async fn test_real_docker_builds_multi_arch_on_a_named_builder() -> anyhow::Result<()> {
    require_docker!();
    let Some(builder) = ContainerBuilder::create() else {
        eprintln!("skipping: could not create a docker-container builder (no network?)");
        return Ok(());
    };

    let ws = workspace();
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "payload", driver = "bash", run = "echo payload > $OUT", out = "payload.txt")
target(
    name = "dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch\nCOPY app/payload.txt /payload.txt\n' > $OUT",
    out = "Dockerfile",
)
target(
    name = "img",
    driver = "oci.docker_build",
    context = [":dockerfile", ":payload"],
    platforms = ["linux/amd64", "linux/arm64"],
    builder = "{name}",
)
"#,
            name = builder.name
        ),
    );

    let tar = archive_of(&ws, "//app:img").await?;
    let manifest_list: String = archive_file(
        &tar,
        &blob_path(&digest_of(&archive_file(&tar, "index.json"))),
    )
    .chars()
    .filter(|c| !c.is_whitespace())
    .collect();
    for arch in ["amd64", "arm64"] {
        assert!(
            manifest_list.contains(&format!("\"architecture\":\"{arch}\"")),
            "the named builder must have produced a {arch} entry, got: {manifest_list}"
        );
    }
    Ok(())
}

/// On a stock Docker Engine the default builder cannot write an image archive,
/// because the `docker` driver has no file exporters. So *every* `docker_build`
/// build fails there, whatever `format` says. BuildKit's own message names the
/// exporter but not the solution, so heph has to add it.
///
/// Runs only on such a host: a containerd-backed daemon does not fail this way.
#[tokio::test]
async fn test_real_docker_default_builder_without_exporters_is_diagnosable() -> anyhow::Result<()> {
    require_docker!();
    if default_builder_can_export() {
        eprintln!("skipping: this host's default builder can export archives, nothing to diagnose");
        return Ok(());
    }

    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"
target(name = "payload", driver = "bash", run = "echo payload > $OUT", out = "payload.txt")
target(
    name = "dockerfile",
    driver = "bash",
    run = "printf 'FROM scratch\nCOPY app/payload.txt /payload.txt\n' > $OUT",
    out = "Dockerfile",
)
target(name = "img", driver = "oci.docker_build", context = [":dockerfile", ":payload"])
"#,
    );

    let err = ws
        .run("//app:img")
        .await
        .err()
        .expect("a builder with no file exporters cannot build a docker_build target");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("docker-container") && msg.contains("builder ="),
        "the error must say how to fix it, got: {msg}"
    );
    // BuildKit's own message is still there.
    assert!(msg.contains("exporter is not supported"), "got: {msg}");
    Ok(())
}
