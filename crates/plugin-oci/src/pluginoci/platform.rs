//! The builder-platform probe, as a target.
//!
//! `docker_build` with no explicit `platforms` builds whatever the buildx builder
//! defaults to. Nothing else in the cache key varies by platform: the remote key
//! is `package/name/hashin`, with no arch segment. So that default has to reach
//! the key. Otherwise an arm64 laptop and an amd64 runner compute the same key
//! for different image bytes, and each gets images of the wrong architecture
//! from the shared cache.
//!
//! This makes the answer a **target**: `//@heph/oci:platform` runs
//! `docker buildx inspect --bootstrap` and writes the platform it reports. A
//! `docker_build` that needs the platform depends on this target, so the
//! platform enters the image's key as an ordinary input hash. The probe is
//! visible in `heph inspect deps` and runs once for all the image targets of a
//! run. Its subprocess gets the cancellation and log handling of every other
//! target.
//!
//! # Cached locally, never remotely
//!
//! `cache = {enabled: True, remote: False}`. Without the local cache, the probe
//! would run on every invocation, because an uncached dep must execute to
//! produce the hashout its consumer needs.
//!
//! Remote caching would be a bug, because the answer is host state: one
//! machine's answer would serve another machine. Each machine keeps its own
//! answer, so the key of each image holds the platform it was built for. The
//! *images* themselves still share the remote cache.
//!
//! # When it re-probes
//!
//! The env vars that select which daemon and which builder answer are hashed
//! into the def (see [`ENV_KEYS`]), so a change to any of them re-probes. So
//! does a different `builder`, which is part of the target's address.
//!
//! The probe does **not** notice `docker buildx use <other>`, which changes the
//! default builder in docker's own state and moves no env var. The old default
//! then stays in use, but no artifact is wrong: the recorded platform is passed
//! explicitly as `--platform`, so the image and its key agree. Set `platforms`
//! explicitly to build without the probe.

use anyhow::Context as _;
use async_trait::async_trait;
use futures::future::BoxFuture;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hmodel::htpkg::PkgBuf;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as OutPath};
use hplugin::driver::targetdef::{CacheConfig, Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse,
};
use hplugin::provider::{
    ConfigRequest as ProviderConfigRequest, ConfigResponse as ProviderConfigResponse, GetError,
    GetRequest, GetResponse, ListPackageResponse, ListPackagesRequest, ListRequest, ListResponse,
    ProbeRequest, ProbeResponse, Provider as EProvider, TargetSpec,
};
use std::hash::Hash as _;
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3;

/// The virtual package the probe target lives in.
pub const PKG: &str = "@heph/oci";
/// The probe target's name. A `builder` addr arg selects a non-default builder.
pub const TARGET: &str = "platform";
/// Addr arg naming the buildx builder to ask. Absent means the current one.
pub const BUILDER_ARG: &str = "builder";

/// The shared registry blob store's target name, in [`PKG`].
///
/// `oci_pull` caches per target, so without this store two images that share a
/// base layer would each download it. Registry blobs are addressed by digest, so
/// one store serves every pull: an entry is used only if it hashes to its digest.
pub const BLOBS_TARGET: &str = "blobs";

/// Where the blob store mounts in a pulling target's sandbox.
const BLOBS_MOUNT: &str = ".heph-oci-blobs";

/// Environment variable that holds the path of the blob store's directory.
pub const BLOBS_ENV: &str = "HEPH_OCI_BLOBS";

/// The blob store's address, as written in a dep.
pub(crate) fn blobs_addr() -> String {
    format!("//{PKG}:{BLOBS_TARGET}")
}

/// The scratch reference every pulling target carries.
///
/// It is `hashed: false, runtime: false`: it materializes no artifacts, and it
/// must not reach the target's cache key, because a pull returns the same image
/// whether the store was warm or empty.
pub(crate) fn blobs_input() -> hplugin::driver::targetdef::Input {
    hdriver_support::scratch::input(
        hplugin::driver::TargetAddr::parse(&blobs_addr(), &PkgBuf::from(""))
            .expect("the blob store addr is a constant and always parses"),
        0,
    )
}

/// The file the probe writes, relative to the workspace root.
const OUT_PATH: &str = "@heph/oci/platform.txt";

/// Host env vars that decide which daemon and builder answer the probe. They are
/// hashed into the def, so a change to any of them re-probes. The `pass_env` of
/// `exec` would do the same for a shell version of this target.
const ENV_KEYS: &[&str] = &[
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "BUILDX_BUILDER",
    "DOCKER_CONFIG",
];

/// The probe's def hash: the builder it asks, and the value `env` gives each of
/// [`ENV_KEYS`].
fn def_hash(builder: Option<&str>, env: impl Fn(&str) -> Option<String>) -> Vec<u8> {
    let mut h = Xxh3::new();
    h.update(b"oci_builder_platform/v2");
    // `Hash` tells `None` from an empty string and puts a boundary after each
    // one, which `update` does not.
    builder.hash(&mut h);
    for key in ENV_KEYS {
        (*key, env(key)).hash(&mut h);
    }
    format!("{:x}", h.digest()).into_bytes()
}

/// The address of the probe target for `builder`, as written in a dep.
pub(crate) fn addr_for(builder: Option<&str>) -> String {
    match builder {
        Some(b) => format!("//{PKG}:{TARGET}@{BUILDER_ARG}={b}"),
        None => format!("//{PKG}:{TARGET}"),
    }
}

/// Declares `//@heph/oci:platform` and `//@heph/oci:blobs`. Targets that use the
/// `oci_*` drivers come from the workspace's own provider.
pub struct Provider {
    /// The full name the probe target selects [`Driver`] by:
    /// `<plugin>.builder_platform`. The plugin's name is its registration key
    /// or its manifest `name`. This crate does not decide it, so the caller
    /// passes it in.
    driver: String,
}

impl Provider {
    /// `plugin` is the name of the plugin this provider and [`Driver`] are
    /// registered under (`PluginInit.name`, or a cdylib's `CreateConfig.name`).
    pub fn new(plugin: &str) -> Self {
        Provider {
            driver: format!("{plugin}.builder_platform"),
        }
    }
}

impl EProvider for Provider {
    fn config(&self, _req: ProviderConfigRequest) -> anyhow::Result<ProviderConfigResponse> {
        // Empty local name: the provider is reachable as the plugin itself.
        Ok(ProviderConfigResponse {
            name: String::new(),
        })
    }

    /// The probe's `builder`, naming the buildx builder it asks.
    fn address_args(&self) -> Vec<String> {
        vec![BUILDER_ARG.to_owned()]
    }

    fn list<'a>(
        &'a self,
        _req: ListRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>>
    {
        // Deliberately not listed: a `docker_build` depends on the probe, and no
        // user builds it by name. Listed, it would show up in every
        // `heph query //...`.
        Box::pin(async move {
            Ok(Box::new(std::iter::empty())
                as Box<
                    dyn Iterator<Item = anyhow::Result<ListResponse>> + Send,
                >)
        })
    }

    fn list_packages<'a>(
        &'a self,
        _req: ListPackagesRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<
        'a,
        anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
    > {
        Box::pin(async move {
            let items: Vec<anyhow::Result<ListPackageResponse>> = vec![Ok(ListPackageResponse {
                pkg: PkgBuf::from(PKG),
            })];
            Ok(Box::new(items.into_iter())
                as Box<
                    dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send,
                >)
        })
    }

    fn get<'a>(
        &'a self,
        req: GetRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        Box::pin(async move {
            if req.addr.package != PKG {
                return Err(GetError::NotFound);
            }
            // The shared blob store. This is a `scratch` declaration, not a
            // buildable target: the engine resolves, locks and mounts the
            // directory. `oci_pull` writes registry blobs into it, because a
            // directory in the sandbox is deleted with the sandbox.
            if req.addr.name == BLOBS_TARGET {
                return Ok(GetResponse {
                    meta: None,
                    target_spec: TargetSpec {
                        addr: req.addr,
                        driver: "scratch".to_string(),
                        config: std::collections::HashMap::from([
                            (
                                "path".to_string(),
                                hcore::htvalue::Value::String(BLOBS_MOUNT.to_string()),
                            ),
                            (
                                "env".to_string(),
                                hcore::htvalue::Value::String(BLOBS_ENV.to_string()),
                            ),
                            // Concurrent writers are safe because of how
                            // `registry::pull_blob` writes. Each download has a
                            // temp file of its own, is checked against its
                            // digest as it streams, and is renamed into place
                            // whole. Two concurrent pulls of one blob leave the
                            // same bytes.
                            (
                                "access".to_string(),
                                hcore::htvalue::Value::String("shared".to_string()),
                            ),
                            // The *image* is platform-specific; the *blob store*
                            // is not. Blobs are opaque bytes named by digest, so
                            // one store can hold amd64 and arm64 layers and is
                            // valid on every machine. So no `version` is set: an
                            // empty one declares the slot portable.
                            ("remote".to_string(), hcore::htvalue::Value::Bool(false)),
                        ]),
                        ..Default::default()
                    },
                });
            }
            if req.addr.name != TARGET {
                return Err(GetError::NotFound);
            }
            Ok(GetResponse {
                meta: None,
                target_spec: TargetSpec {
                    addr: req.addr,
                    driver: self.driver.clone(),
                    ..Default::default()
                },
            })
        })
    }

    fn probe<'a>(
        &'a self,
        _req: ProbeRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        Box::pin(async move { Ok(ProbeResponse { states: vec![] }) })
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct PlatformDef {
    /// The builder to ask, from the addr arg. `None` is buildx's current one.
    builder: Option<String>,
}

pub struct Driver {
    docker_bin: String,
}

impl Default for Driver {
    fn default() -> Self {
        Driver::new()
    }
}

impl Driver {
    pub fn new() -> Self {
        Driver::with_binary("docker")
    }

    /// Point the driver at a different binary. Public so tests can substitute a
    /// fake without a daemon.
    pub fn with_binary(bin: impl Into<String>) -> Self {
        Driver {
            docker_bin: bin.into(),
        }
    }
}

#[async_trait]
impl ManagedDriver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "builder_platform".to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        hplugin::driver::DriverSchema::default()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let builder = addr.args.get(BUILDER_ARG).cloned();
        // Never hashed.
        let resources = hplugin::driver::Resources::from_config(&req.target_spec.config)
            .with_context(|| format!("oci builder platform {}", addr.format()))?;

        // The env is read here, not in `run`, because it is an *input*. It has to
        // be in the hash, or a switch of daemon or builder would serve the
        // answer of the previous one.
        let hash = def_hash(builder.as_deref(), |key| std::env::var(key).ok());

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(PlatformDef { builder }),
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![OutPath {
                        content: Content::FilePath(OUT_PATH.to_string()),
                        codegen_tree: CodegenMode::None,
                        collect: true,
                    }],
                }],
                // Cached locally, never remotely: see the module docs.
                cache: CacheConfig::on(false),
                hash,
                resources,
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
        let def = req.request.target.def_de::<PlatformDef>().clone();
        let out = req.sandbox_pkg_dir.join("platform.txt");
        let cwd = req.sandbox_ws_dir.clone();

        let mut argv = vec![
            self.docker_bin.clone(),
            "buildx".to_string(),
            "inspect".to_string(),
            "--bootstrap".to_string(),
        ];
        if let Some(builder) = &def.builder {
            argv.push(builder.clone());
        }

        let mut io = super::docker_build::tool_io(&mut req.request);
        // stdout is the answer (it becomes `platform.txt`), never the log.
        let stdout = super::docker_build::run_tool(
            argv,
            &cwd,
            req.request.ca_bundle.as_deref(),
            "docker buildx inspect",
            hdriver_support::run_log::Streams::STDERR,
            &mut io,
            ctoken,
        )
        .await
        .with_context(|| {
            let which = def.builder.as_deref().map_or_else(
                || "the current builder".to_string(),
                |b| format!("builder {b:?}"),
            );
            format!(
                "asking {which} for its default platform — a `docker_build` with no `platforms` \
                     needs it for the cache key. Set `platforms` explicitly to skip this probe."
            )
        })?;

        let platform = super::docker_build::parse_builder_platform(&stdout)?;
        tokio::fs::write(&out, &platform)
            .await
            .with_context(|| format!("write platform {out:?}"))?;

        Ok(ManagedRunResponse::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hplugin::provider::TargetSpec;
    use std::collections::HashMap;

    /// The `scratch` driver must accept the `blobs` spec.
    ///
    /// A `scratch` declaration refuses unknown fields. Without this test, a field
    /// that the declaration does not have fails every target that references the
    /// store, and only the slower `oci_docker` e2e test shows it.
    #[tokio::test]
    async fn the_blobs_spec_parses_as_a_declaration() {
        let addr = hmodel::htaddr::parse_addr(&blobs_addr()).expect("addr");
        let resp = Provider::new("oci")
            .get(
                GetRequest {
                    request_id: "req".to_string(),
                    addr,
                    states: vec![],
                    executor: std::sync::Arc::new(hplugin::provider::NoopExecutor),
                },
                &StdCancellationToken::new(),
            )
            .await
            .expect("the provider serves the blob store");
        hbuiltins::pluginscratch::parse_declaration(&resp.target_spec)
            .expect("the blobs spec must parse as a scratch declaration");
    }

    /// The probe target names its driver under the plugin's *actual* name. A
    /// workspace that loads this plugin under another manifest `name` registers
    /// the driver as `<that>.builder_platform`; a hardcoded `oci.` prefix would
    /// leave the probe naming a driver that does not exist.
    #[tokio::test]
    async fn the_probe_names_its_driver_under_the_plugin_name() {
        let addr = hmodel::htaddr::parse_addr(&addr_for(None)).expect("addr");
        let resp = Provider::new("containers")
            .get(
                GetRequest {
                    request_id: "req".to_string(),
                    addr,
                    states: vec![],
                    executor: std::sync::Arc::new(hplugin::provider::NoopExecutor),
                },
                &StdCancellationToken::new(),
            )
            .await
            .expect("the provider serves the probe");
        assert_eq!(resp.target_spec.driver, "containers.builder_platform");
    }

    #[test]
    fn addr_carries_the_builder_as_an_arg() {
        assert_eq!(addr_for(None), "//@heph/oci:platform");
        assert_eq!(
            addr_for(Some("multi")),
            "//@heph/oci:platform@builder=multi"
        );
    }

    async fn parse(addr: &str) -> ParseResponse {
        let addr = hmodel::htaddr::parse_addr(addr).expect("addr");
        Driver::new()
            .parse(
                ParseRequest {
                    request_id: "req".to_string(),
                    target_spec: Arc::new(TargetSpec {
                        addr,
                        driver: "oci.builder_platform".to_string(),
                        config: HashMap::new(),
                        labels: vec![],
                        ..Default::default()
                    }),
                },
                &StdCancellationToken::new(),
            )
            .await
            .expect("parse")
    }

    /// Without the local cache, the probe runs on every invocation. Remote
    /// caching would be a bug: the answer is host state, and one machine's
    /// answer would serve another machine.
    #[tokio::test]
    async fn cached_locally_never_remotely() {
        let cache = parse("//@heph/oci:platform").await.target_def.cache;
        assert!(cache.enabled, "a warm run must not re-probe");
        assert!(
            !cache.remote_enabled,
            "the platform is host state and must never be published"
        );
    }

    /// A switch of daemon or builder must re-probe, so the env vars that select
    /// them are hashed into the def.
    #[tokio::test]
    async fn the_selecting_env_is_in_the_key() {
        // The var is restored before the test returns. `set_var` is unsafe only
        // because another thread could read the environment during the change.
        let before = std::env::var("DOCKER_HOST").ok();
        unsafe { std::env::set_var("DOCKER_HOST", "unix:///one.sock") };
        let a = parse("//@heph/oci:platform").await.target_def.hash;
        unsafe { std::env::set_var("DOCKER_HOST", "unix:///two.sock") };
        let b = parse("//@heph/oci:platform").await.target_def.hash;
        match before {
            Some(v) => unsafe { std::env::set_var("DOCKER_HOST", v) },
            None => unsafe { std::env::remove_var("DOCKER_HOST") },
        }
        assert_ne!(a, b, "a different daemon must re-probe");
    }

    /// An unset variable is not an empty one, and no value reads as the next
    /// variable.
    #[test]
    fn the_def_hash_tells_the_env_values_apart() {
        let hash = |host: Option<&str>, context: Option<&str>| {
            def_hash(None, |key| {
                match key {
                    "DOCKER_HOST" => host,
                    "DOCKER_CONTEXT" => context,
                    _ => None,
                }
                .map(str::to_owned)
            })
        };
        assert_ne!(hash(None, None), hash(Some(""), None));
        assert_ne!(
            hash(Some("aDOCKER_CONTEXTb"), None),
            hash(Some("a"), Some("bDOCKER_CONTEXT"))
        );
    }

    /// Two builders answer with two different default platforms, so they must
    /// not share one cached answer.
    #[tokio::test]
    async fn a_named_builder_keys_apart() {
        let default = parse("//@heph/oci:platform").await.target_def.hash;
        let named = parse("//@heph/oci:platform@builder=multi")
            .await
            .target_def
            .hash;
        assert_ne!(default, named);
    }
}
