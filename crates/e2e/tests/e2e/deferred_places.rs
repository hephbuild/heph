//! Two targets that differ only in which of two values fills their third
//! option have two keys, though the driver hashes nothing: the key's records
//! say which content fills which place (`docs/CACHE_KEYS.md`).
//!
//! The driver is a loaded one that returns a constant def hash, so nothing but
//! the inputs heph makes of the `${read://…}` references can tell the targets
//! apart. Both are asked for at one address: with a shared key the second one
//! would be served what the first one wrote.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::common::artifact_string;
use super::driver_dep_address::{Bench, Fixed, Naming, USE, dep, row};
use super::recorded_hashes::protocol;
use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::engine::{OutputMatcher, ResultOptions};
use hmodel::htaddr::parse_addr;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path};
use hplugin::driver::targetdef::{CacheConfig, Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Deferred,
    DriverSchema, ParseRequest, ParseResponse,
};
use hplugin::htspec::Spec;
use serde_json::json;
use std::sync::Arc;

/// Config for a `places` target.
#[derive(Spec)]
struct PlacesSpec {
    /// The first value.
    #[spec(required)]
    a: Deferred<String>,
    /// The second value.
    #[spec(required)]
    b: Deferred<String>,
    /// The third value.
    #[spec(required)]
    c: Deferred<String>,
}

type PlacesDef = [Deferred<String>; 3];

/// Writes its three values to its output, and says nothing of them in its def
/// hash.
struct Places;

#[async_trait]
impl ManagedDriver for Places {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "places".to_owned(),
        })
    }

    fn schema(&self) -> DriverSchema {
        PlacesSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let PlacesSpec { a, b, c } = PlacesSpec::from(&req.target_spec.config)?;
        let def: PlacesDef = [a, b, c];
        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                raw_def: Arc::new(def),
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![Path {
                        content: Content::FilePath(format!("{}/{}", addr.package, addr.name)),
                        codegen_tree: CodegenMode::None,
                        collect: true,
                    }],
                }],
                hash: b"everything but the inputs".to_vec(),
                cache: CacheConfig::on(false),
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
        req: ManagedRunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let target = &req.request.target;
        let [a, b, c] = target.def_de::<PlacesDef>();
        let resolve = |d| req.request.resolve(d);
        let text = format!("a={} b={} c={}", resolve(a)?, resolve(b)?, resolve(c)?);
        std::fs::create_dir_all(&req.sandbox_pkg_dir).context("create the package directory")?;
        std::fs::write(req.sandbox_pkg_dir.join(&target.addr.name), text)
            .context("write the output")?;
        Ok(ManagedRunResponse::default())
    }
}

/// `$<i>` as `${read://…}` of the producer that `addr` names.
fn read_of(addr: fn(usize) -> String) -> Naming {
    Box::new(move |i| format!("${{read:{}}}", addr(i)))
}

/// `//d:dep1` under a name that sorts behind `//d:dep2`, with the same text.
fn renamed(i: usize) -> String {
    match i {
        1 => "//d:renamed1".to_owned(),
        i => dep(i),
    }
}

/// `a = X, b = Y, c = X` and `a = X, b = Y, c = Y`.
#[tokio::test]
async fn which_value_an_option_reads_is_in_the_key_of_a_driver_that_hashes_nothing()
-> anyhow::Result<()> {
    let bench = Bench::over(
        protocol,
        Fixed::new(),
        vec![("places", vec![Box::new(Places)])],
    )?;
    let addr = parse_addr(USE)?;
    let rows = [
        (
            row("places", json!({"a": "$1", "b": "$2", "c": "$1"})),
            "a=content 1 b=content 2 c=content 1",
        ),
        (
            row("places", json!({"a": "$1", "b": "$2", "c": "$2"})),
            "a=content 1 b=content 2 c=content 2",
        ),
    ];

    let mut keys = Vec::new();
    let mut texts = Vec::new();
    for (row, _) in &rows {
        // The bench serves this row at `USE` from here on.
        let (def, key) = bench.keys(row, read_of(dep)).await?;
        assert_eq!(
            bench.keys(row, read_of(renamed)).await?,
            (def, key.clone()),
            "renaming a producer moves the key"
        );
        keys.push(key);

        let ran = Arc::clone(&bench.engine)
            .result_addr(
                bench.engine.new_state(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        texts.push(artifact_string(&ran));
    }
    assert_eq!(
        texts,
        rows.map(|(_, text)| text),
        "each target reads its own values, not what the other one left in the cache"
    );
    assert_ne!(keys.first(), keys.last(), "two targets share a key");
    Ok(())
}
