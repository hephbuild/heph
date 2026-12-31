//! What the author of a plugin writes, and what heph makes of it.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use anyhow::Context as _;
use hcore::htvalue::Value;
use hengine::engine::{Config, Engine, OutputMatcher, ResultOptions};
use hplugin::function::{FnArgs, FnCallContext};
use plugin_sdk::addr::parse_addr;
use plugin_sdk::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DriverSchema,
    ParseRequest, ParseResponse,
};
use plugin_sdk::provider::{self, Provider};
use plugin_sdk::{BoxFuture, Cancellable, ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use plugin_testkit::{Plugin, loaded, parts};
use std::path::Path;
use std::sync::Arc;

/// A provider and a driver that reports this name, or fails with this error.
struct Named(Result<&'static str, &'static str>);

#[async_trait::async_trait]
impl ManagedDriver for Named {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        let name = self.0.map_err(anyhow::Error::msg)?.to_owned();
        Ok(ConfigResponse { name })
    }

    fn schema(&self) -> DriverSchema {
        DriverSchema::default()
    }

    async fn parse(
        &self,
        _: ParseRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        anyhow::bail!("not asked")
    }

    async fn apply_transitive(
        &self,
        _: ApplyTransitiveRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        anyhow::bail!("not asked")
    }

    async fn run<'a, 'io>(
        &self,
        _: ManagedRunRequest<'a, 'io>,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        anyhow::bail!("not asked")
    }
}

type Items<T> = Box<dyn Iterator<Item = anyhow::Result<T>> + Send>;

impl Provider for Named {
    fn config(&self, _: provider::ConfigRequest) -> anyhow::Result<provider::ConfigResponse> {
        let name = self.0.map_err(anyhow::Error::msg)?.to_owned();
        Ok(provider::ConfigResponse { name })
    }

    fn list_packages<'a>(
        &'a self,
        _: provider::ListPackagesRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Items<provider::ListPackageResponse>>> {
        Box::pin(async { anyhow::bail!("not asked") })
    }

    fn list<'a>(
        &'a self,
        _: provider::ListRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Items<provider::ListResponse>>> {
        Box::pin(async { anyhow::bail!("not asked") })
    }

    fn get<'a>(
        &'a self,
        _: provider::GetRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<provider::GetResponse, provider::GetError>> {
        Box::pin(async { Err(provider::GetError::NotFound) })
    }

    fn probe<'a>(
        &'a self,
        _: provider::ProbeRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<provider::ProbeResponse>> {
        Box::pin(async { anyhow::bail!("not asked") })
    }
}

#[tokio::test]
async fn a_provider_has_the_name_that_it_says_and_no_other() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let engine_has = |says: Result<&'static str, &'static str>| {
        let mut engine = Engine::new(Config::for_tests(home.path()))?;
        engine.register_plugin("toy", move |init| {
            parts("toy", &init.root, &init.home, move |_| {
                Ok(Plugin::new().provider(Arc::new(Named(says))))
            })
        })?;
        let mut plugins = engine.plugins().into_iter();
        let toy = plugins.find(|it| it.name == "toy").context("the plugin")?;
        anyhow::Ok(toy.provider.clone())
    };
    // A provider with an empty name gets the name of the plugin.
    for (says, name) in [("", "toy"), ("toy", "toy"), ("targets", "toy.targets")] {
        assert_eq!(engine_has(Ok(says))?.as_deref(), Some(name), "{says:?}");
    }
    let why = engine_has(Err("no name today")).expect_err("a provider without a name");
    let why = format!("{why:#}");
    assert!(why.contains("no name today"), "{why}");
    Ok(())
}

#[tokio::test]
async fn a_driver_has_the_name_that_it_says_and_no_other() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let toy = |of: &'static [Result<&'static str, &'static str>]| {
        loaded("toy", Path::new("/"), home.path(), move |_| {
            let drivers = of.iter().map(|name| Arc::new(Named(*name)) as Arc<_>);
            Ok(drivers.fold(Plugin::new(), Plugin::driver))
        })
    };
    let plugin = toy(&[Ok("compile"), Ok("link")])?;
    let names: Vec<_> = plugin.drivers.iter().map(|(name, _)| &**name).collect();
    assert_eq!(names, ["compile", "link"]);
    for (name, driver) in &plugin.drivers {
        assert_eq!(driver.config(ConfigRequest {})?.name, *name);
    }
    let why = toy(&[Err("no name today")]).expect_err("a driver without a name");
    let why = format!("{why:#}");
    assert!(why.contains("no name today"), "{why}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_needs_the_sdk_alone() -> anyhow::Result<()> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugin-example/Cargo.toml");
    let manifest = std::fs::read_to_string(manifest)?;
    let (_, needs) = manifest
        .split_once("[dependencies]\n")
        .context("its dependencies")?;
    assert_eq!(
        needs.trim(),
        r#"plugin-sdk = { path = "../plugin-sdk" }"#,
        "an author would have to depend on more than the SDK"
    );

    let dir = hcore::fsutil::tempdir()?;
    let mut engine = Engine::new(Config::for_tests(dir.path()))?;
    engine.register_plugin("example", |init| {
        parts("example", &init.root, &init.home, plugin_example::build)
    })?;
    let engine = Arc::new(engine);

    let root = Path::new("/");
    let functions = engine.function_registry();
    let greeting = functions.resolve("example", "greeting")?;
    let cx = FnCallContext { pkg: "", root };
    let said = greeting.func.call(&cx, FnArgs::default()).await?;
    assert_eq!(*said.value(), Value::String("hello\n".to_owned()));

    let state = engine.new_state();
    let addr = parse_addr("//example:hello")?;
    let result = engine
        .clone()
        .result_addr(state, &addr, OutputMatcher::All, &ResultOptions::default())
        .await?;
    let artifact = result.artifacts.first().context("its output")?;
    let mut tar = Vec::new();
    std::io::Read::read_to_end(&mut artifact.reader()?, &mut tar)?;
    let wrote = tar.windows(6).any(|bytes| bytes == b"hello\n");
    assert!(wrote, "what the driver wrote is not in its output");
    Ok(())
}
