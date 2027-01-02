//! `oci_runner`: a target that describes a container, so other targets can run
//! inside it.
//!
//! It has the same contract as every other runner: the output is a
//! `runner.json`, and consumers name this target with `runner = "//svc:runner"`.
//!
//! # The fingerprint is the image digest
//!
//! The fingerprint is the image's content digest, resolved from the daemon when
//! the runner target is built. When `:latest` points at a new image, the digest
//! moves. That moves this target's hashout, which re-keys every consumer.
//! Nothing else records which container a build ran in.
//!
//! # One container, not one `docker run` per target
//!
//! The `oci` exec runner (`pluginoci::exec_runner`) holds one container open for
//! the build and runs each target in it with `docker exec`.
//!
//! A `docker run` per target would be slower. It would also need the target's
//! sandbox directory and working directory in its argv, and the prefix of a
//! `wrap` runner is the same argv for every target that uses it.
//!
//! # Mounts have the same paths as on the host
//!
//! Every absolute path the driver computed (tool symlinks, `$OUT`, `SRC_*`) is a
//! host path. The workspace root and heph's home are therefore bind-mounted
//! **at the same paths inside the container**. With a mount at another path, the
//! target would get paths that do not exist, and nothing would report it.

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as OutPath};
use hplugin::driver::targetdef::{CacheConfig, Input, InputMode, InputOrigin, Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse, TargetAddr,
};
use hplugin::htspec::Spec;
use std::collections::BTreeMap;
use std::hash::Hash as _;
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3;

const FORMAT_VERSION: u32 = 2;
const OUT_FILE: &str = "runner.json";

/// Where an `image` given as a target address is read from in the sandbox.
const IMAGE_ORIGIN: &str = "image";

/// Longest ref read from an `image` target's output. A docker reference is much
/// shorter. Anything longer is not a ref (an image archive named by mistake),
/// and is refused before it is read into memory.
const MAX_REF_LEN: u64 = 4096;

/// What a target `image` must be, for every error about one that is not.
const NOT_A_REF: &str =
    "`image` must name a target whose output is one image ref, such as an `oci.load`";

#[derive(Spec)]
pub(crate) struct TargetSpec {
    /// The image to run targets in: an `oci.load` target (`":load"`,
    /// `"//svc:load"`), or an image reference already in the local daemon
    /// (`"myimage:dev"`).
    ///
    /// A target is the usual form. The runner depends on it and reads the ref
    /// it loaded from its output. So the ref is written once, on the load, and
    /// the runner uses the load's tag, whether it is derived or fixed.
    ///
    /// A reference must already be in the daemon, put there from outside the
    /// build: the runner depends on nothing. An image the build loads is named
    /// by its `oci.load` target instead.
    #[spec(required)]
    pub image: String,
    /// Extra `docker run` arguments for the held container: `--network`,
    /// additional `-v` mounts, `--user`. The workspace and heph mounts are
    /// added automatically and must not be repeated here.
    pub run_args: Vec<String>,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 1 cpu. Never hashed.
    pub resources: hplugin::driver::Resources,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct OciRunnerDef {
    pub image: ImageSource,
    pub run_args: Vec<String>,
}

/// Where the runner learns which image to inspect.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ImageSource {
    /// A reference written in the BUILD file, already in the daemon.
    Ref(String),
    /// The ref the `image` target wrote to its single output (an `oci.load`),
    /// read at run. Holds that target's address, formatted, for messages only:
    /// it is kept off the def hash, where the input edge hashes the target by
    /// its content.
    Target(String),
}

#[derive(Debug)]
pub struct Driver {
    docker_bin: String,
}

impl Default for Driver {
    fn default() -> Self {
        Self::new()
    }
}

impl Driver {
    pub fn new() -> Self {
        Self {
            docker_bin: "docker".to_string(),
        }
    }

    /// Use `docker_bin` instead of `docker` from `PATH`.
    pub fn with_docker_bin(mut self, docker_bin: impl Into<String>) -> Self {
        self.docker_bin = docker_bin.into();
        self
    }
}

#[async_trait]
impl ManagedDriver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "runner".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        TargetSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        // Refused by name, not as an unknown key. Older BUILD files use `deps` to
        // make a reference runner wait for its load, and the error gives the fix.
        if req.target_spec.config.contains_key("deps") {
            anyhow::bail!(
                "oci.runner takes no `deps`: name the `oci.load` target as `image` \
                 (`image = \":load\"`), which depends on it"
            );
        }
        let spec = TargetSpec::from(&req.target_spec.config)?;
        let pkg = req.target_spec.addr.package.clone();
        if spec.image.is_empty() {
            anyhow::bail!(
                "oci.runner: `image` must name an `oci.load` target or an image reference"
            );
        }
        let image_target = if super::is_addr(&spec.image) {
            Some(
                TargetAddr::parse(&spec.image, &pkg)
                    .with_context(|| format!("parse `image` target {:?}", spec.image))?,
            )
        } else {
            None
        };

        let def = OciRunnerDef {
            image: match &image_target {
                Some(addr) => ImageSource::Target(addr.to_string()),
                None => ImageSource::Ref(spec.image.clone()),
            },
            run_args: spec.run_args.clone(),
        };

        let mut h = Xxh3::new();
        h.update(b"oci_runner");
        h.update(&FORMAT_VERSION.to_le_bytes());
        // `Hash` puts a boundary after each string, `update` does not. An
        // image a target produces is hashed through the input edge, by its
        // content, never its address.
        match &def.image {
            ImageSource::Ref(r) => Some(r.as_str()),
            ImageSource::Target(_) => None,
        }
        .hash(&mut h);
        def.run_args.hash(&mut h);
        let hash = format!("{:x}", h.digest()).into_bytes();

        // `runtime: true`: the run reads the ref out of the sandbox.
        let inputs = image_target
            .into_iter()
            .map(|r#ref| Input {
                dep_name: String::new(),
                r#ref,
                mode: InputMode::Standard,
                origin: InputOrigin::Unspecified,
                origin_id: IMAGE_ORIGIN.to_string(),
                annotations: BTreeMap::new(),
                hashed: true,
                runtime: true,
            })
            .collect();

        // Never cached, whichever way `image` is given. The digest depends on
        // this daemon's image store, and nothing in this target's key follows
        // it. A load's output is its ref, and with a fixed `tag` those bytes are
        // the same for every image it loads. So a target `image` keeps its key
        // across a reload, and a cached runner would describe the old image.
        // From a remote cache, the digest one machine found would also key the
        // builds of another.
        //
        // The cost is one `docker image inspect` per build. Consumers key on the
        // bytes of `runner.json`, which move when the digest does, so they stay
        // cache hits until the image changes.

        let out_path = hmodel::htpkg::join_rel_checked(pkg.as_str(), OUT_FILE)
            .with_context(|| format!("resolving {OUT_FILE} in package {pkg}"))?;

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                inputs,
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![OutPath {
                        content: Content::FilePath(out_path),
                        codegen_tree: CodegenMode::None,
                        collect: true,
                    }],
                }],
                cache: CacheConfig::off(),
                hash,
                resources: spec.resources,
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        mut req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let def = req.request.target.def_de::<OciRunnerDef>().clone();
        let image = match &def.image {
            ImageSource::Ref(r) => r.clone(),
            ImageSource::Target(addr) => {
                let path = super::dep_single_file(&req, IMAGE_ORIGIN).with_context(|| {
                    format!("locating the ref the `image` target {addr} wrote; {NOT_A_REF}")
                })?;
                read_image_ref(&path, addr)?
            }
        };

        // The digest, from the daemon. A tag can point at a new image, and a
        // fingerprint that held the tag would not move when that happens.
        let digest = {
            let argv = vec![
                self.docker_bin.clone(),
                "image".to_string(),
                "inspect".to_string(),
                "--format".to_string(),
                "{{.Id}}".to_string(),
                image.clone(),
            ];
            let cwd = req.sandbox_ws_dir.clone();
            let mut io = super::docker_build::tool_io(&mut req.request);
            // stdout is the image digest (data), never the log.
            super::docker_build::run_tool(
                argv,
                &cwd,
                req.request.ca_bundle.as_deref(),
                "docker image inspect",
                hdriver_support::run_log::Streams::STDERR,
                &mut io,
                ctoken,
            )
            .await
            .with_context(|| match &def.image {
                ImageSource::Ref(_) => format!(
                    "resolving the digest of image {image:?}. It must already be in the local \
                     daemon — name the `oci.load` target that puts it there as `image`, so \
                     loading it comes first and its ref is the one inspected."
                ),
                ImageSource::Target(addr) => format!(
                    "resolving the digest of image {image:?}, the ref the `image` target {addr} \
                     wrote. It must be in the local daemon this runner asks: {addr} must load \
                     the image it names there, as an `oci.load` does."
                ),
            })?
            .trim()
            .to_string()
        };
        if digest.is_empty() {
            anyhow::bail!(
                "docker reported no digest for image {image:?}; cannot fingerprint the container"
            );
        }

        // The runner is this plugin's own `oci`, not the builtin `session`. A
        // `session` runs `heph __runner-agent` inside the image, which fails on
        // a macOS host: the binary is Darwin and the image is Linux. Its launch
        // argv also cannot carry a cwd per exec. `docker exec` needs nothing of
        // heph inside the image. See `pluginoci::exec_runner`.
        //
        // Mounts are not declared here, because they depend on this machine, and
        // these bytes are in the key of every target that runs there. heph tells
        // the runner the workspace root and its home at run
        // (`RunnerCtx::visible_dirs`), and the runner mounts them.
        let doc = serde_json::json!({
            "version": 1,
            "fingerprint": format!("oci:{digest}"),
            "runner": crate::pluginoci::exec_runner::RUNNER_NAME,
            "config": {
                // By digest, not by tag: the container that runs the build must
                // be the one the fingerprint describes, even if the tag moves
                // mid-build.
                "image": digest,
                "run_args": def.run_args.clone(),
                "docker": self.docker_bin.clone(),
            },
        });

        let out = req.sandbox_pkg_dir.join(OUT_FILE);
        tokio::fs::write(&out, serde_json::to_vec_pretty(&doc)?)
            .await
            .with_context(|| format!("write {out:?}"))?;

        Ok(ManagedRunResponse::default())
    }
}

/// The image ref an `image` target wrote: one line, surrounding whitespace
/// dropped (`oci.load` writes none; a hand-written `echo` adds a newline).
///
/// Everything else is refused. An empty output, or one of more than one line, is
/// not a ref. Inspecting a guess would fingerprint the wrong image, or fail with
/// a message about the guess. A leading `-` is refused too: docker would read
/// the ref as a flag.
///
/// `addr` is the `image` target's address, named in every error.
fn read_image_ref(path: &std::path::Path, addr: &str) -> anyhow::Result<String> {
    use std::io::Read as _;
    let mut raw = Vec::new();
    std::fs::File::open(path)
        .with_context(|| format!("open the output of the `image` target {addr} ({path:?})"))?
        // One byte over the cap, so an over-long file is told apart from one
        // exactly at it without reading the rest of it.
        .take(MAX_REF_LEN + 1)
        .read_to_end(&mut raw)
        .with_context(|| format!("read the output of the `image` target {addr} ({path:?})"))?;
    let what = || format!("the output of the `image` target {addr} ({path:?})");
    anyhow::ensure!(
        u64::try_from(raw.len()).is_ok_and(|n| n <= MAX_REF_LEN),
        "{} is over {MAX_REF_LEN} bytes; {NOT_A_REF}",
        what()
    );
    let text = std::str::from_utf8(&raw)
        .with_context(|| format!("{} is not text; {NOT_A_REF}", what()))?
        .trim();
    anyhow::ensure!(!text.is_empty(), "{} is empty; {NOT_A_REF}", what());
    anyhow::ensure!(
        !text.contains(char::is_whitespace),
        "{} holds more than one word ({text:?}); {NOT_A_REF}",
        what()
    );
    anyhow::ensure!(
        !text.starts_with('-'),
        "{} starts with `-` ({text:?}), which docker would read as a flag; {NOT_A_REF}",
        what()
    );
    Ok(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hcore::htvalue::Value;
    use hmodel::htaddr::parse_addr;
    use std::collections::HashMap;

    async fn parse(addr: &str, pairs: &[(&str, Value)]) -> anyhow::Result<TargetDef> {
        let config: HashMap<String, Value> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect();
        let req = ParseRequest {
            request_id: "test".to_string(),
            target_spec: Arc::new(hplugin::provider::TargetSpec {
                addr: parse_addr(addr)?,
                driver: "oci.runner".to_string(),
                config,
                ..Default::default()
            }),
        };
        Ok(Driver::new()
            .parse(req, &StdCancellationToken::new())
            .await?
            .target_def)
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    /// A target `image` is a hashed edge the run can read, in this package
    /// when relative; the runner is then uncached so a fixed-tag reload is seen.
    #[tokio::test]
    async fn a_target_image_is_a_runtime_edge_and_uncached() -> anyhow::Result<()> {
        let def = parse("//svc:runner", &[("image", s(":load"))]).await?;
        let edge = def
            .inputs
            .iter()
            .find(|i| i.origin_id == IMAGE_ORIGIN)
            .expect("an `image` edge");
        assert_eq!(edge.r#ref.r#ref.format(), "//svc:load");
        assert!(edge.hashed && edge.runtime);
        assert_eq!(
            def.def::<OciRunnerDef>().image,
            ImageSource::Target("//svc:load".to_string())
        );
        assert!(!def.cache.enabled);

        let abs = parse("//svc:runner", &[("image", s("//img:load"))]).await?;
        let edge = abs.inputs.iter().find(|i| i.origin_id == IMAGE_ORIGIN);
        assert_eq!(
            edge.map(|i| i.r#ref.r#ref.format()).as_deref(),
            Some("//img:load")
        );
        Ok(())
    }

    /// The edge of an `image` target, as `image = value` in `//svc:runner`
    /// parses it.
    async fn image_edge(runner: &str, value: &str) -> anyhow::Result<Input> {
        let def = parse(runner, &[("image", s(value))]).await?;
        def.inputs
            .into_iter()
            .find(|i| i.origin_id == IMAGE_ORIGIN)
            .context("an `image` edge")
    }

    /// An output group and variant args are part of the address the edge
    /// names, and the address the def keeps for messages is the same one.
    #[tokio::test]
    async fn a_target_image_keeps_its_group_and_args() -> anyhow::Result<()> {
        let edge = image_edge("//svc:runner", "//svc:load|grp").await?;
        assert_eq!(edge.r#ref.r#ref.format(), "//svc:load");
        assert_eq!(edge.r#ref.output.as_deref(), Some("grp"));
        assert_eq!(edge.r#ref.to_string(), "//svc:load|grp");

        let edge = image_edge("//svc:runner", "//svc:load@os=linux").await?;
        assert_eq!(edge.r#ref.r#ref.format(), "//svc:load@os=linux");

        let def = parse("//svc:runner", &[("image", s("//svc:load|grp"))]).await?;
        assert_eq!(
            def.def::<OciRunnerDef>().image,
            ImageSource::Target("//svc:load|grp".to_string())
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_unparseable_target_image_names_the_value() -> anyhow::Result<()> {
        let Err(err) = parse("//svc:runner", &[("image", s("//svc:lo:ad"))]).await else {
            anyhow::bail!("`//svc:lo:ad` is not an address");
        };
        let err = format!("{err:#}");
        assert!(
            err.contains("parse `image` target \"//svc:lo:ad\""),
            "{err}"
        );
        Ok(())
    }

    /// A relative `image` in the root package resolves there, not to `//svc`
    /// or to an empty package that is not the root.
    #[tokio::test]
    async fn a_root_package_runner_resolves_a_relative_image_to_the_root() -> anyhow::Result<()> {
        let edge = image_edge("//:runner", ":load").await?;
        assert_eq!(edge.r#ref.r#ref.format(), "//:load");
        Ok(())
    }

    /// `deps` is refused with a message that gives the migration, for both forms
    /// of `image`, not as an unknown key.
    #[tokio::test]
    async fn deps_is_refused_with_the_migration() {
        for image in [":load", "app:dev"] {
            let Err(err) = parse(
                "//svc:runner",
                &[("image", s(image)), ("deps", Value::List(vec![s(":load")]))],
            )
            .await
            else {
                panic!("deps must be refused with image {image:?}");
            };
            let msg = format!("{err:#}");
            assert!(
                msg.contains("takes no `deps`") && msg.contains("as `image`"),
                "{msg}"
            );
        }
    }

    /// A reference `image` adds no edge (the runner depends on nothing), and is
    /// not cached either: the daemon may retag it between builds.
    #[tokio::test]
    async fn a_reference_image_adds_no_edge_and_is_uncached() -> anyhow::Result<()> {
        let def = parse("//svc:runner", &[("image", s("app:dev"))]).await?;
        assert!(def.inputs.is_empty(), "{} inputs", def.inputs.len());
        assert_eq!(
            def.def::<OciRunnerDef>().image,
            ImageSource::Ref("app:dev".to_string())
        );
        assert!(!def.cache.enabled && !def.cache.remote_enabled);
        Ok(())
    }

    /// A runner's def hash as a literal: one that moves by accident makes every
    /// consumer of every reference runner miss.
    #[tokio::test]
    async fn a_reference_runner_keeps_its_def_hash() -> anyhow::Result<()> {
        let def = parse(
            "//svc:runner",
            &[
                ("image", s("app:dev")),
                ("run_args", Value::List(vec![s("--network=host")])),
            ],
        )
        .await?;
        assert_eq!(std::str::from_utf8(&def.hash)?, "660d4e9ee040c1c0");
        Ok(())
    }

    /// A reference that looks like the target marker cannot collide with it.
    #[tokio::test]
    async fn a_target_and_a_reference_never_share_a_def_hash() -> anyhow::Result<()> {
        let target = parse("//svc:runner", &[("image", s(":load"))]).await?;
        let reference = parse("//svc:runner", &[("image", s("target"))]).await?;
        assert_ne!(target.hash, reference.hash);
        Ok(())
    }

    /// The two runners put the same bytes one after the other.
    #[tokio::test]
    async fn an_image_and_its_run_args_are_told_apart_in_the_def_hash() -> anyhow::Result<()> {
        let hash = async |image: &str, arg: &str| {
            let args = Value::List(vec![s(arg)]);
            parse("//svc:runner", &[("image", s(image)), ("run_args", args)])
                .await
                .map(|def| def.hash)
        };
        assert_ne!(hash("app", "-v").await?, hash("app-", "v").await?);
        Ok(())
    }

    #[test]
    fn the_ref_is_read_trimmed() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("load.ref");
        std::fs::write(&path, "bwan-rc-playwright:v1.57.0\n")?;
        assert_eq!(
            read_image_ref(&path, "//svc:load")?,
            "bwan-rc-playwright:v1.57.0"
        );
        std::fs::write(&path, "localhost:5000/app:9f2c")?;
        assert_eq!(
            read_image_ref(&path, "//svc:load")?,
            "localhost:5000/app:9f2c"
        );
        Ok(())
    }

    /// An output that is not a ref is refused with a message that says what
    /// `image` expects. The runner never inspects a guess.
    #[test]
    fn what_is_not_a_ref_is_refused() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("out");
        let over = "a".repeat(usize::try_from(MAX_REF_LEN)? + 1);
        let at_cap = "a".repeat(usize::try_from(MAX_REF_LEN)?);
        let cases: [(&[u8], &str); 8] = [
            (b"", "is empty"),
            (b" \n\t\n", "is empty"),
            (b"app:dev\nother:tag\n", "more than one word"),
            (b"app dev", "more than one word"),
            (b"\xff\xfe\x00", "is not text"),
            (over.as_bytes(), "over 4096 bytes"),
            (b"--help", "read as a flag"),
            (b"-app:dev\n", "read as a flag"),
        ];
        for (body, want) in cases {
            std::fs::write(&path, body)?;
            let err = format!(
                "{:#}",
                read_image_ref(&path, "//svc:load").expect_err("refused")
            );
            assert!(err.contains(want), "{body:?}: {err}");
            assert!(err.contains("oci.load"), "{body:?}: {err}");
            assert!(err.contains("//svc:load"), "{body:?}: {err}");
        }
        std::fs::write(&path, &at_cap)?;
        assert_eq!(read_image_ref(&path, "//svc:load")?, at_cap);
        Ok(())
    }

    /// The bytes of a `runner.json`, which are in the key of every target that
    /// runs there: they name neither the workspace's root nor heph's home, so
    /// two checkouts, on two machines, share those keys.
    #[tokio::test]
    async fn runner_json_golden() -> anyhow::Result<()> {
        use crate::pluginoci::testfake::{Sandbox, run_request};

        let sbx = Sandbox::new("svc");
        let docker = sbx.fake("docker", "echo sha256:feedface");
        let root = "/w/checkout";
        let def = parse(
            "//svc:runner",
            &[
                ("image", s("app:dev")),
                ("run_args", Value::List(vec![s("--network=host")])),
            ],
        )
        .await?;
        let request_id = "test".to_string();
        let mut req = run_request(&request_id, "hashin", &def, &sbx, &[]);
        req.request.tree_root_path = root.into();
        Driver::new()
            .with_docker_bin(&docker)
            .run(req, &StdCancellationToken::new())
            .await?;

        let text = std::fs::read_to_string(sbx.pkg.join(OUT_FILE))?.replace(&docker, "<docker>");
        assert_eq!(
            text,
            r#"{
  "config": {
    "docker": "<docker>",
    "image": "sha256:feedface",
    "run_args": [
      "--network=host"
    ]
  },
  "fingerprint": "oci:sha256:feedface",
  "runner": "oci",
  "version": 1
}"#
        );
        // Sandboxes are in heph's home, which the driver could only learn there.
        let sandbox = sbx.dir.path().to_string_lossy();
        for place in [root, &*sandbox] {
            assert!(!text.contains(place), "{place} is in {text}");
        }
        Ok(())
    }
}
