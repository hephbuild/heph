use anyhow::Context as _;
use async_trait::async_trait;
use futures::future::BoxFuture;
use hcore::hasync::Cancellable;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse, RunRequest, RunResponse,
    targetdef::{
        Output, TargetDef,
        path::{CodegenMode, Content, Path},
    },
};
use hplugin::provider::{
    ConfigRequest as ProviderConfigRequest, ConfigResponse as ProviderConfigResponse, GetError,
    GetRequest, GetResponse, ListPackageResponse, ListPackagesRequest, ListRequest, ListResponse,
    ProbeRequest, ProbeResponse, Provider as EProvider, TargetSpec,
};
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3;

use crate::raw_file::raw_file_response;

const PKG: &str = "@heph/bin";
/// The builtin plugin the hostbin provider and driver ship in. Both report it
/// as their local name too, so each is reachable as plain `hostbin` — which
/// is also the driver name the provider's targets select.
pub const PLUGIN_NAME: &str = "hostbin";

fn find_binary(name: &str) -> anyhow::Result<String> {
    let path = which::which(name)?;
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("binary path for '{}' is not valid UTF-8", name))
}

pub struct Provider;

impl EProvider for Provider {
    fn config(&self, _req: ProviderConfigRequest) -> anyhow::Result<ProviderConfigResponse> {
        Ok(ProviderConfigResponse {
            // The plugin's own name: reachable as `hostbin`.
            name: PLUGIN_NAME.to_string(),
        })
    }

    fn list<'a>(
        &'a self,
        _req: ListRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>>
    {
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

            Ok(GetResponse {
                meta: None,
                target_spec: TargetSpec {
                    addr: req.addr,
                    driver: PLUGIN_NAME.to_string(),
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

/// Where the launcher of `bin_name` is staged, from the workspace root.
fn launcher_path(bin_name: &str) -> String {
    format!("__heph/hostbin/{bin_name}")
}

/// The run's one artifact: a script that execs `bin_path`. Its hashout is over
/// the script and the path it is staged at.
fn launcher(bin_name: &str, bin_path: &str) -> RunResponse {
    let script = format!("#!/bin/sh\nexec {bin_path} \"$@\"\n");
    raw_file_response(script.into_bytes(), &launcher_path(bin_name), true)
}

#[derive(serde::Serialize)]
struct HostBinDef {
    bin_name: String,
}

pub struct Driver;

#[async_trait]
impl hplugin::driver::Driver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: PLUGIN_NAME.to_string(),
        })
    }

    /// The hostbin driver takes no target config (it keys off the target name).
    fn schema(&self) -> hplugin::driver::DriverSchema {
        hplugin::driver::DriverSchema::default()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let bin_name = req.target_spec.addr.name.clone();
        // The only key this driver reads; never hashed.
        let resources = hplugin::driver::Resources::from_config(&req.target_spec.config)
            .with_context(|| format!("hostbin {}", req.target_spec.addr.format()))?;

        let mut h = Xxh3::new();
        h.update(bin_name.as_bytes());
        let hash = format!("{:x}", h.digest()).into_bytes();

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(HostBinDef {
                    bin_name: bin_name.clone(),
                }),
                outputs: vec![Output {
                    group: "".to_string(),
                    paths: vec![Path {
                        content: Content::FilePath(launcher_path(&bin_name)),
                        codegen_tree: CodegenMode::None,
                        collect: false,
                    }],
                }],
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
        req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        let def = req.target.def::<HostBinDef>();
        let bin_path = find_binary(&def.bin_name)?;

        Ok(launcher(&def.bin_name, &bin_path))
    }

    async fn run_shell<'a, 'io>(
        &self,
        _req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        anyhow::bail!("run_shell not implemented for hostbin")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hmodel::htaddr::parse_addr;
    use hplugin::driver::{Driver as EDriver, RunRequest, outputartifact};
    use hplugin::provider::Provider as EProvider;

    fn make_ctoken() -> StdCancellationToken {
        StdCancellationToken::new()
    }

    // --- provider ---

    #[tokio::test]
    async fn test_provider_get_wrong_package_returns_not_found() {
        let provider = Provider;
        let ctoken = make_ctoken();
        let addr = parse_addr("//other/pkg:sh").unwrap();
        let result = provider
            .get(
                GetRequest {
                    request_id: "test".to_string(),
                    addr,
                    states: vec![],
                    executor: std::sync::Arc::new(NoopExecutor),
                },
                &ctoken,
            )
            .await;
        assert!(matches!(result, Err(GetError::NotFound)));
    }

    #[tokio::test]
    async fn test_provider_get_any_name_returns_spec() {
        let provider = Provider;
        let ctoken = make_ctoken();
        let addr = parse_addr("//@heph/bin:definitely_not_installed_xyz").unwrap();
        let result = provider
            .get(
                GetRequest {
                    request_id: "test".to_string(),
                    addr,
                    states: vec![],
                    executor: std::sync::Arc::new(NoopExecutor),
                },
                &ctoken,
            )
            .await
            .unwrap();
        assert_eq!(result.target_spec.driver, PLUGIN_NAME);
        assert_eq!(result.target_spec.addr.name, "definitely_not_installed_xyz");
    }

    #[tokio::test]
    async fn test_provider_list_packages_returns_heph_bin() {
        let provider = Provider;
        let ctoken = make_ctoken();
        let result = provider
            .list_packages(
                ListPackagesRequest {
                    prefix: PkgBuf::from(""),
                },
                &ctoken,
            )
            .await
            .unwrap();
        let pkgs: Vec<_> = result.map(|r| r.unwrap().pkg).collect();
        assert_eq!(pkgs.len(), 1);
        assert_eq!(pkgs[0], PKG);
    }

    #[tokio::test]
    async fn test_provider_list_returns_empty() {
        let provider = Provider;
        let ctoken = make_ctoken();
        let result = provider
            .list(
                ListRequest {
                    request_id: "test".to_string(),
                    package: PkgBuf::from(PKG),
                    states: vec![],
                    executor: std::sync::Arc::new(hplugin::provider::NoopExecutor),
                },
                &ctoken,
            )
            .await
            .unwrap();
        assert_eq!(result.count(), 0);
    }

    // --- driver ---

    fn make_parse_request(bin_name: &str) -> ParseRequest {
        ParseRequest {
            request_id: "test".to_string(),
            target_spec: std::sync::Arc::new(TargetSpec {
                addr: parse_addr(&format!("//@heph/bin:{}", bin_name)).unwrap(),
                driver: PLUGIN_NAME.to_string(),
                ..Default::default()
            }),
        }
    }

    fn make_run_request<'a>(
        target: &'a TargetDef,
        request_id: &'a String,
        sandbox_dir: &std::path::Path,
        hashin: &'a str,
    ) -> RunRequest<'a, 'static> {
        let mut req = RunRequest::new(request_id, target, sandbox_dir);
        req.tree_root_path = sandbox_dir.to_path_buf();
        req.hashin = Some(hashin);
        req
    }

    #[tokio::test]
    async fn test_driver_parse_stores_bin_name() {
        let driver = Driver;
        let ctoken = make_ctoken();
        let res = driver
            .parse(make_parse_request("sh"), &ctoken)
            .await
            .unwrap();
        let def = res.target_def.def::<HostBinDef>();
        assert_eq!(def.bin_name, "sh");
    }

    #[tokio::test]
    async fn test_driver_run_missing_binary_errors() {
        let driver = Driver;
        let ctoken = make_ctoken();
        let parse_res = driver
            .parse(
                make_parse_request("__definitely_not_a_real_binary_xyz__"),
                &ctoken,
            )
            .await
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let request_id = "test".to_string();
        let hashin = String::new();
        let req = make_run_request(&parse_res.target_def, &request_id, tmp.path(), &hashin);
        assert!(driver.run(req, &ctoken).await.is_err());
    }

    #[tokio::test]
    async fn test_driver_run_produces_exec_script() {
        let driver = Driver;
        let ctoken = make_ctoken();
        let parse_res = driver
            .parse(make_parse_request("sh"), &ctoken)
            .await
            .unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let request_id = "test".to_string();
        let hashin = String::new();
        let req = make_run_request(&parse_res.target_def, &request_id, tmp.path(), &hashin);

        let res = driver.run(req, &ctoken).await.unwrap();
        assert_eq!(res.artifacts.len(), 1);

        let artifact = &res.artifacts[0];
        assert_eq!(artifact.name, "sh");
        assert_eq!(artifact.r#type, outputartifact::Type::Output);

        let script = match &artifact.content {
            outputartifact::Content::Raw(raw) => {
                assert!(raw.x, "script must be executable");
                assert_eq!(raw.path, "__heph/hostbin/sh");
                String::from_utf8(raw.data.clone()).unwrap()
            }
            _ => panic!("expected Raw content"),
        };

        assert!(script.starts_with("#!/bin/sh\n"), "missing shebang");
        let sh_path = find_binary("sh").unwrap();
        assert!(
            script.contains(&format!("exec {} \"$@\"", sh_path)),
            "exec line missing or wrong path"
        );
    }

    /// A launcher's name is its path in a consumer's sandbox, so two names for
    /// one script are two results.
    #[test]
    fn a_launchers_hashout_covers_its_name_and_its_script() {
        let hashout = |name: &str, bin: &str| launcher(name, bin).artifacts.remove(0).hashout;
        assert_ne!(hashout("vi", "/bin/vim"), hashout("vim", "/bin/vim"));
        assert_ne!(hashout("vi", "/bin/vim"), hashout("vi", "/usr/bin/vim"));
    }

    #[tokio::test]
    async fn test_driver_run_hash_is_stable() {
        let driver = Driver;
        let ctoken = make_ctoken();
        let parse_res = driver
            .parse(make_parse_request("sh"), &ctoken)
            .await
            .unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let request_id = "test".to_string();
        let hashin = String::new();

        let req1 = make_run_request(&parse_res.target_def, &request_id, tmp.path(), &hashin);
        let req2 = make_run_request(&parse_res.target_def, &request_id, tmp.path(), &hashin);

        let res1 = driver.run(req1, &ctoken).await.unwrap();
        let res2 = driver.run(req2, &ctoken).await.unwrap();
        assert_eq!(res1.artifacts[0].hashout, res2.artifacts[0].hashout);
    }

    struct NoopExecutor;
    impl hplugin::provider::ProviderExecutor for NoopExecutor {
        fn result<'a>(
            &'a self,
            _addr: &'a hmodel::htaddr::Addr,
        ) -> futures::future::BoxFuture<'a, anyhow::Result<std::sync::Arc<hplugin::eresult::EResult>>>
        {
            Box::pin(async { anyhow::bail!("noop") })
        }

        fn query<'a>(
            &'a self,
            _m: &'a hmodel::htmatcher::Matcher,
            _extra_skip: &'a [String],
        ) -> futures::future::BoxFuture<'a, anyhow::Result<Vec<hmodel::htaddr::Addr>>> {
            Box::pin(async { anyhow::bail!("noop") })
        }
    }
}
